//! Failure classification with grace periods, outage safety, cancel cooldown and blocklist,
//! and explicit request retries with backoff.
#![recursion_limit = "256"]

mod common;

use common::*;
use serde_json::json;
use std::time::Duration;
use time::OffsetDateTime;

async fn chosen_episode(e: &Exec, ep: u16, tag: &str) -> (String, String) {
    let title = format!("Slow.Horses.S01E{ep:02}.1080p.WEB-DL.x264-{tag}");
    let (hash, r) = e.publish(
        &title,
        &title,
        vec![(format!("{title}.mkv"), mkv(1))],
        1.5,
        false,
    );
    e.search_results(&format!("Slow Horses S01E{ep:02}"), vec![r]);
    let (s, v, text) = e.json(e.post("/api/v1/plans").json(&json!({ "media_id": format!("episode:tvdb:372264:1:{ep}"), "execute": true, "replan": true }))).await;
    assert_eq!(s, 201, "{text}");
    let id = v["plan"]["execution"]["grabs"][0]
        .as_str()
        .unwrap_or_else(|| panic!("{text}"))
        .to_string();
    (id, hash)
}

async fn downloading_episode(e: &Exec, ep: u16, tag: &str) -> (String, String) {
    let (id, hash) = chosen_episode(e, ep, tag).await;
    e.tick().await;
    assert_eq!(e.grab_row(&id).state, "downloading");
    (id, hash)
}

#[tokio::test]
async fn client_errors_and_external_removal_are_classified_after_grace() {
    let e = start_exec(ExecOptions::default()).await;
    let t0 = OffsetDateTime::now_utc();
    // Persistent client error: failed and blocklisted after the grace period.
    let (id, hash) = downloading_episode(&e, 2, "ERR").await;
    e.set_state(&hash, "error", 0.2);
    e.tick_at(t0).await;
    assert_eq!(e.grab_row(&id).state, "downloading", "within grace");
    let (_, v, _) = e.json(e.get(&format!("/api/v1/queue/{id}"))).await;
    assert_eq!(v["grab"]["status"], "client_error");
    e.tick_at(t0 + Duration::from_secs(31 * 60)).await;
    let g = e.grab_row(&id);
    assert_eq!(
        (g.state.as_str(), g.failure.as_deref()),
        ("failed", Some("client_error"))
    );
    let (_, v, _) = e.json(e.get("/api/v1/blocklist")).await;
    assert_eq!(v["items"].as_array().unwrap().len(), 1);
    // The incomplete torrent was stopped.
    assert!(
        e.fake
            .lock()
            .unwrap()
            .log
            .iter()
            .any(|l| l == &format!("pause {hash}"))
    );

    // Removed from the client by someone else: failed (not blocklisted) after the grace period.
    let (id, hash) = downloading_episode(&e, 4, "GONE").await;
    e.fake.lock().unwrap().torrents.remove(&hash);
    e.tick_at(t0 + Duration::from_secs(32 * 60)).await;
    assert_eq!(e.grab_row(&id).state, "downloading");
    e.tick_at(t0 + Duration::from_secs(43 * 60)).await;
    let g = e.grab_row(&id);
    assert_eq!(
        (g.state.as_str(), g.failure.as_deref()),
        ("failed", Some("removed_from_client"))
    );
    let (_, v, _) = e.json(e.get("/api/v1/blocklist")).await;
    assert_eq!(v["items"].as_array().unwrap().len(), 1, "not blocklisted");

    // Category changed by the user: released (no longer managed), nothing touched.
    let (id, hash) = downloading_episode(&e, 5, "MINE").await;
    e.fake
        .lock()
        .unwrap()
        .torrents
        .get_mut(&hash)
        .unwrap()
        .category = "my-own".into();
    e.tick().await;
    let g = e.grab_row(&id);
    assert_eq!((g.state.as_str(), g.active), ("released", false));
    assert!(e.fake.lock().unwrap().torrents.contains_key(&hash));
}

#[tokio::test]
async fn a_download_without_progress_fails_at_the_stall_timeout_whatever_its_label() {
    let e = start_exec(ExecOptions {
        stall_timeout_minutes: Some(30),
        ..Default::default()
    })
    .await;
    let (id, hash) = downloading_episode(&e, 6, "PEERS").await;
    let t0 = OffsetDateTime::now_utc();
    let at = |m: u64| t0 + Duration::from_secs(m * 60);
    let clock = |e: &Exec| e.grab_row(&id).stalled_since;
    let still = |e: &Exec, why: &str| {
        let g = e.grab_row(&id);
        assert_eq!(g.state, "downloading", "{why}: {:?}", g.last_error);
    };
    // Downloading with peers connected but nothing arriving. qBittorrent labels a forced
    // download `forcedDL` whatever its speed, the embedded engine `downloading` while any
    // peer is connected: neither is a stalled label, and neither is progress.
    e.set_state(&hash, "forcedDL", 0.2);
    e.tick_at(at(0)).await;
    assert_eq!(clock(&e), None, "progress since the first observation");
    e.tick_at(at(1)).await;
    assert!(clock(&e).is_some(), "no progress while downloading");
    e.set_state(&hash, "downloading", 0.2);
    e.tick_at(at(20)).await;
    still(&e, "19 of 30 min");
    // Progress resets the clock.
    e.set_state(&hash, "downloading", 0.21);
    e.tick_at(at(25)).await;
    assert_eq!(clock(&e), None);
    e.tick_at(at(26)).await;
    e.tick_at(at(50)).await;
    still(&e, "24 min since the last progress");
    // Paused by the user: never failed, however long; resuming starts a new clock.
    let (s, _, text) = e.json(e.post(&format!("/api/v1/queue/{id}/pause"))).await;
    assert_eq!(s, 200, "{text}");
    e.tick_at(at(170)).await;
    still(&e, "paused by the user");
    assert_eq!(clock(&e), None);
    let (s, _, text) = e.json(e.post(&format!("/api/v1/queue/{id}/resume"))).await;
    assert_eq!(s, 200, "{text}");
    e.tick_at(at(171)).await;
    assert!(clock(&e).is_some());
    // Checking, moving or queued in the client: not downloading, the clock resets.
    for (i, label) in ["checkingDL", "moving", "queuedDL"].into_iter().enumerate() {
        e.set_state(&hash, label, 0.21);
        e.tick_at(at(200 + 60 * i as u64)).await;
        still(&e, label);
        assert_eq!(clock(&e), None, "{label}");
    }
    e.set_state(&hash, "downloading", 0.21);
    e.tick_at(at(400)).await;
    e.tick_at(at(420)).await;
    still(&e, "20 min observed");
    // Two hours without an answer from the client do not count: 20 min observed before,
    // 9 after is still within the timeout.
    e.fake.lock().unwrap().down = true;
    e.tick_at(at(480)).await;
    e.tick_at(at(540)).await;
    e.fake.lock().unwrap().down = false;
    e.tick_at(at(540)).await;
    still(&e, "the outage is not time without progress");
    e.tick_at(at(549)).await;
    still(&e, "29 min observed");
    // 31 min observed without progress: failed and blocklisted as any stall is.
    e.tick_at(at(551)).await;
    let g = e.grab_row(&id);
    assert_eq!(
        (g.state.as_str(), g.failure.as_deref()),
        ("failed", Some("stalled")),
        "{:?}",
        g.last_error
    );
    let msg = g.last_error.unwrap_or_default();
    assert!(
        msg.contains("no download progress for 31 min (downloading)"),
        "{msg}"
    );
    let (_, v, _) = e.json(e.get("/api/v1/blocklist")).await;
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["reason"], "stalled");
    // The incomplete torrent was stopped (once by the user earlier, once at the failure).
    let pauses = e
        .fake
        .lock()
        .unwrap()
        .log
        .iter()
        .filter(|l| *l == &format!("pause {hash}"))
        .count();
    assert_eq!(pauses, 2);
}

#[tokio::test]
async fn client_outage_changes_nothing() {
    let e = start_exec(ExecOptions::default()).await;
    let (id, hash) = downloading_episode(&e, 2, "OUT").await;
    // The last answer saw it downloading without progress: its stall clock runs. It stalls,
    // still without progress.
    let clock = e.grab_row(&id).stalled_since;
    assert!(clock.is_some());
    let progress = e.grab_row(&id).progress.unwrap();
    e.set_state(&hash, "stalledDL", progress);
    e.fake.lock().unwrap().down = true;
    let t0 = OffsetDateTime::now_utc();
    for h in [1u64, 5, 14, 30] {
        e.tick_at(t0 + Duration::from_secs(h * 3600)).await;
    }
    let g = e.grab_row(&id);
    assert_eq!(
        g.state, "downloading",
        "no absence or stall inferred without answers"
    );
    assert!(g.absent_since.is_none() && g.stalled_since == clock);
    let (_, v, _) = e.json(e.get("/api/v1/system/tasks")).await;
    let dl = v["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "downloads")
        .unwrap()
        .clone();
    assert!(
        dl["last_result"]["poll"]["client_error"]
            .as_str()
            .unwrap()
            .contains("unavailable"),
        "{dl}"
    );
    // Answers again after 30 h, still without progress: those hours were not observed, so
    // they are not time without progress (the 12 h timeout is far from reached).
    e.fake.lock().unwrap().down = false;
    e.tick_at(t0 + Duration::from_secs(30 * 3600)).await;
    let g = e.grab_row(&id);
    assert_eq!(g.state, "downloading", "{:?}", g.last_error);
    assert_eq!(g.client_state.as_deref(), Some("stalled"));
}

/// The stall clock of a new install's first download over a restart: `before` is what each poll
/// sees until the process stops (minutes, the client's label, and whether it moved), then Arr
/// is off for two hours. Returns the state at each of `after` (minutes since the start).
async fn stall_over_a_restart(
    tag: &str,
    before: &[(u64, &str, bool)],
    after: &[u64],
) -> Vec<String> {
    let mut e = start_exec(ExecOptions {
        stall_timeout_minutes: Some(30),
        ..Default::default()
    })
    .await;
    let (id, hash) = chosen_episode(&e, 6, tag).await;
    let t0 = OffsetDateTime::now_utc();
    assert_eq!(arr::downloads::submit_due(&e.state, t0).await.unwrap(), 1);
    let stall = Duration::from_secs(30 * 60);
    let at = |m: u64| t0 + Duration::from_secs(m * 60);
    let mut progress = 0.2;
    for (m, label, moved) in before {
        progress += if *moved { 0.01 } else { 0.0 };
        e.set_state(&hash, label, progress);
        arr::downloads::poll(&e.state, at(*m), stall).await.unwrap();
    }
    assert!(e.grab_row(&id).stalled_since.is_some());
    e.restart().await;
    let mut seen = vec![];
    for m in after {
        arr::downloads::poll(&e.state, at(*m), stall).await.unwrap();
        seen.push(e.grab_row(&id).state);
    }
    seen
}

#[tokio::test]
async fn time_arr_was_off_never_counts_as_a_stall_and_time_it_watched_always_does() {
    // Its clock starts at the very last poll before the stop, after a long time of progress.
    let moved: Vec<_> = (0..=40).map(|m| (m, "downloading", m < 40)).collect();
    assert_eq!(
        stall_over_a_restart("LATE", &moved, &[160, 189, 191]).await,
        ["downloading", "downloading", "failed"]
    );
    // It stood still for 20 minutes before the stop (nothing about it changed): 10 are left.
    let still: Vec<_> = (0..=21).map(|m| (m, "downloading", m < 2)).collect();
    assert_eq!(
        stall_over_a_restart("HALF", &still, &[141, 151, 153]).await,
        ["downloading", "downloading", "failed"]
    );
    // It waited in the client's queue, then started without progress just before the stop.
    let queued = [
        (0, "queuedDL", false),
        (1, "queuedDL", false),
        (2, "downloading", false),
    ];
    assert_eq!(
        stall_over_a_restart("WAIT", &queued, &[122, 151, 153]).await,
        ["downloading", "downloading", "failed"]
    );
}

#[tokio::test]
async fn cancel_blocklists_on_request_and_holds_automatic_searches() {
    let e = start_exec(ExecOptions::default()).await;
    let (id, hash) = downloading_episode(&e, 2, "CXL").await;
    let (s, v, _) = e
        .json(
            e.post(&format!("/api/v1/queue/{id}/cancel"))
                .json(&json!({ "blocklist": true })),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["grab"]["state"], "cancelled");
    assert!(
        e.fake.lock().unwrap().torrents.contains_key(&hash),
        "kept by default"
    );
    assert_eq!(
        e.fake.lock().unwrap().torrents[&hash].state,
        "pausedDL",
        "incomplete torrent stopped"
    );
    let (_, v, _) = e.json(e.get("/api/v1/blocklist")).await;
    let entry = v["items"][0].clone();
    assert_eq!(entry["reason"], "cancelled");
    // Cooldown: an explicit backlog search skips the held episode.
    let (_, v, _) = e
        .json(e.get("/api/v1/wanted?media_id=episode:tvdb:372264:1:2"))
        .await;
    assert!(v["items"][0]["next_search_at"].is_string(), "{v}");
    let before = e.mock.lock().unwrap().log.len();
    let (_, c, _) = e
        .json(
            e.post("/api/v1/commands")
                .json(&json!({ "name": "search_missing", "media_id": "series:tvdb:372264" })),
        )
        .await;
    e.tick().await;
    let queries: Vec<String> = e.mock.lock().unwrap().log[before..].to_vec();
    assert!(!queries.iter().any(|q| q.contains("S01E02")), "{queries:?}");
    let _ = c;
    // The blocklisted release is never grabbed again; removing the entry allows it.
    let (_, v, _) = e
        .json(e.post("/api/v1/plans").json(
            &json!({ "media_id": "episode:tvdb:372264:1:2", "execute": true, "replan": true }),
        ))
        .await;
    assert!(
        v["plan"]["execution"]["grabs"]
            .as_array()
            .unwrap()
            .is_empty(),
        "{v}"
    );
    let (s, _, _) = e
        .json(e.delete(&format!("/api/v1/blocklist/{}", entry["id"])))
        .await;
    assert_eq!(s, 200);
    // The old torrent is still in the client (kept): a new grab of the same hash is refused
    // as foreign-free duplicate only if active; it was cancelled, so it reconciles.
    let (_, v, _) = e
        .json(e.post("/api/v1/plans").json(
            &json!({ "media_id": "episode:tvdb:372264:1:2", "execute": true, "replan": true }),
        ))
        .await;
    assert_eq!(
        v["plan"]["execution"]["grabs"].as_array().unwrap().len(),
        1,
        "{v}"
    );
}

#[tokio::test]
async fn explicit_requests_retry_with_backoff_until_satisfied() {
    let e = start_exec(ExecOptions::default()).await;
    let t0 = OffsetDateTime::now_utc();
    // Nothing available yet.
    let (s, v, _) = e
        .json(
            e.post("/api/v1/plans")
                .json(&json!({ "media_id": "episode:tvdb:372264:1:6", "execute": true })),
        )
        .await;
    assert_eq!(s, 201);
    assert_eq!(v["plan"]["state"], "blocked");
    let (_, v, _) = e.json(e.get("/api/v1/requests")).await;
    let req = v["items"][0].clone();
    assert_eq!(
        (
            req["target"].as_str(),
            req["state"].as_str(),
            req["attempts"].as_i64()
        ),
        (Some("episode:tvdb:372264:1:6"), Some("active"), Some(1))
    );
    // Not retried before its time; retried after (still nothing), with a longer backoff.
    e.tick_at(t0 + Duration::from_secs(30 * 60)).await;
    let (_, v, _) = e.json(e.get("/api/v1/requests")).await;
    assert_eq!(v["items"][0]["attempts"], 1);
    e.tick_at(t0 + Duration::from_secs(61 * 60)).await;
    let (_, v, _) = e.json(e.get("/api/v1/requests")).await;
    assert_eq!(v["items"][0]["attempts"], 2);
    let next = v["items"][0]["next_attempt_at"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        next.as_str() > arr::import::rfc3339(t0 + Duration::from_secs(61 * 60 + 110 * 60)).as_str(),
        "doubling backoff: {next}"
    );
    // An indexer outage defers without counting an attempt.
    e.mock.lock().unwrap().mode = Mode::Status(503);
    e.tick_at(t0 + Duration::from_secs(4 * 3600)).await;
    let (_, v, _) = e.json(e.get("/api/v1/requests")).await;
    assert_eq!(v["items"][0]["attempts"], 2);
    e.mock.lock().unwrap().mode = Mode::Normal;
    // A release appears: the next retry grabs it and the request is satisfied.
    let title = "Slow.Horses.S01E06.1080p.WEB-DL.x264-LATE";
    let (_, r) = e.publish(
        title,
        title,
        vec![(format!("{title}.mkv"), mkv(1))],
        1.5,
        false,
    );
    e.search_results("Slow Horses S01E06", vec![r]);
    e.tick_at(t0 + Duration::from_secs(6 * 3600)).await;
    let (_, v, _) = e.json(e.get("/api/v1/requests")).await;
    assert_eq!(v["items"][0]["state"], "satisfied", "{v}");
    let (_, q, _) = e.json(e.get("/api/v1/queue")).await;
    assert!(
        q["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["title"] == title)
    );
}

#[tokio::test]
async fn leased_commands_are_requeued_after_restart_and_removal_waits_for_downloads() {
    let mut e = start_exec(ExecOptions::default()).await;
    // A command left running by a dead instance.
    let started = arr::import::rfc3339(OffsetDateTime::now_utc() - Duration::from_secs(60));
    e.state
        .store
        .blocking(move |c| {
            Ok(c.execute(
                "INSERT INTO commands (id, name, media_id, state, created_at, started_at, lease_owner, lease_until, attempts)
                 VALUES ('cmd_000000000000000000000001', 'rss_sync', NULL, 'running', ?1, ?1, 'w_dead', ?1, 0)",
                [started],
            )?)
        })
        .unwrap();
    let recovery = e.restart().await;
    assert_eq!(recovery["commands_requeued"], 1, "{recovery}");
    e.tick().await;
    let (_, v, _) = e
        .json(e.get("/api/v1/commands/cmd_000000000000000000000001"))
        .await;
    assert_eq!(
        (
            v["command"]["state"].as_str(),
            v["command"]["attempts"].as_i64()
        ),
        (Some("completed"), Some(1)),
        "{v}"
    );

    // Removing an item from management waits for its active downloads.
    let (id, _) = downloading_episode(&e, 2, "BUSY").await;
    let (s, v, _) = e.json(e.delete("/api/v1/library/series:tvdb:372264")).await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (409, Some("active_downloads"))
    );
    e.json(e.post(&format!("/api/v1/queue/{id}/cancel"))).await;
    let (s, _, _) = e.json(e.delete("/api/v1/library/series:tvdb:372264")).await;
    assert_eq!(s, 200);
}

// ------------------------------------------------------------------ races with the monitored-only gate
// (the general parts of the coexistence suite's adoption races)

#[tokio::test]
async fn a_release_sent_during_the_search_of_an_add_is_not_held_up_and_wins() {
    let e = start_exec(ExecOptions::default()).await;
    let title = "Slow.Horses.S01E02.1080p.WEB-DL.x264-UM";
    let (_, ep2) = e.publish(
        title,
        title,
        vec![(format!("{title}.mkv"), mkv(2))],
        1.5,
        false,
    );
    e.search_results("Slow Horses S01E02", vec![ep2]);
    // A request for a monitored episode, held in its automatic search by the indexer.
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    e.mock
        .lock()
        .unwrap()
        .held_queries
        .push(("Slow Horses S01E02".into(), gate.clone()));
    let add = tokio::spawn(
        e.post("/api/v1/library")
            .json(&json!({ "media_id": "episode:tvdb:372264:1:2" }))
            .send(),
    );
    let in_search = || {
        e.mock
            .lock()
            .unwrap()
            .log
            .iter()
            .any(|q| q.contains("q=Slow+Horses+S01E02"))
    };
    for _ in 0..1000 {
        if in_search() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(in_search(), "the add reached its search");

    // The add has made its changes, so the removal need not wait for the search. What the
    // search then finds is refused, because the series has left.
    let (s, _, text) = e.json(e.delete("/api/v1/library/series:tvdb:372264")).await;
    assert_eq!(s, 200, "{text}");
    gate.notify_one();
    let r = add.await.unwrap().unwrap();
    let s = r.status().as_u16();
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (409, Some("not_adopted")),
        "{v}"
    );
    let (_, q, _) = e.json(e.get("/api/v1/queue?all=true")).await;
    assert_eq!(q["items"].as_array().map(Vec::len), Some(0), "{q}");
}

#[tokio::test]
async fn a_release_committed_while_a_torrent_is_fetched_records_and_submits_nothing() {
    let e = start_exec(ExecOptions::default()).await;
    let title = "The.Matrix.1999.1080p.WEB-DL.x264-UM";
    let (hash, rel) = e.publish(
        title,
        title,
        vec![(format!("{title}.mkv"), mkv(2))],
        0.05,
        false,
    );
    e.search_results("The Matrix 1999", vec![rel]);
    let (_, v, text) = e.json(e.get("/api/v1/media/movie:tmdb:603/releases")).await;
    let release_ref = v["releases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["decision"]["approved"] == true)
        .unwrap_or_else(|| panic!("an approved release: {text}"))["release_ref"]
        .clone();
    let grab = json!({ "media_id": "movie:tmdb:603", "release_ref": release_ref });

    // The grab passes its check, then its torrent fetch is held open.
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    e.mock.lock().unwrap().download_gate = Some(gate.clone());
    let pending = tokio::spawn(e.post("/api/v1/grabs").json(&grab).send());
    let fetching = || e.mock.lock().unwrap().downloads.contains(&hash);
    for _ in 0..1000 {
        if fetching() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(fetching(), "the torrent fetch started");
    // Nothing is recorded yet, so the removal succeeds while the fetch is pending.
    let (s, _, text) = e.json(e.delete("/api/v1/library/movie:tmdb:603")).await;
    assert_eq!(s, 200, "{text}");
    gate.notify_one();
    let r = pending.await.unwrap().unwrap();
    let status = r.status().as_u16();
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!(
        (status, v["error"]["code"].as_str()),
        (409, Some("not_adopted")),
        "{v}"
    );
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no longer adopted"),
        "{v}"
    );
    // No grab, outbox entry or client add, then or after a worker pass.
    e.tick().await;
    assert!(e.fake.lock().unwrap().add_fields.is_empty());
    let (_, q, _) = e.json(e.get("/api/v1/queue?all=true")).await;
    assert_eq!(q["items"], json!([]), "{q}");

    // Adding the movie again, the same release is grabbed once.
    e.mock.lock().unwrap().download_gate = None;
    e.add("movie:tmdb:603").await;
    let (s, _, text) = e.json(e.post("/api/v1/grabs").json(&grab)).await;
    assert_eq!(s, 201, "{text}");
    e.tick().await;
    assert_eq!(e.fake.lock().unwrap().add_fields.len(), 1);
    assert_eq!(e.fake.lock().unwrap().torrents[&hash].category, "um-movies");
}

#[tokio::test]
async fn an_unmonitored_title_is_never_acquired_by_any_path() {
    let e = start_exec(ExecOptions::default()).await;
    let title = "The.Matrix.1999.1080p.WEB-DL.x264-UM";
    let (_, rel) = e.publish(
        title,
        title,
        vec![(format!("{title}.mkv"), mkv(2))],
        0.05,
        false,
    );
    e.search_results("The Matrix 1999", vec![rel]);
    let (s, _, text) = e
        .json(
            e.patch("/api/v1/library/movie:tmdb:603")
                .json(&json!({ "monitored": false })),
        )
        .await;
    assert_eq!(s, 200, "{text}");
    let (_, v, text) = e.json(e.get("/api/v1/media/movie:tmdb:603/releases")).await;
    let release_ref = v["releases"][0]["release_ref"].clone();
    for (path, body) in [
        (
            "/api/v1/plans",
            json!({ "media_id": "movie:tmdb:603", "execute": true }),
        ),
        (
            "/api/v1/grabs",
            json!({ "media_id": "movie:tmdb:603", "release_ref": release_ref }),
        ),
    ] {
        let (s, v, text) = e.json(e.post(path).json(&body)).await;
        let refused = s == 409 || v["plan"]["execution"]["grabs"] == json!([]);
        assert!(refused, "{path}: {s} {text}");
    }
    e.tick().await;
    assert!(e.fake.lock().unwrap().add_fields.is_empty(), "{text}");
    let (_, q, _) = e.json(e.get("/api/v1/queue?all=true")).await;
    assert_eq!(q["items"], json!([]), "{q}");
}

#[tokio::test]
async fn a_failing_download_step_does_not_stop_the_rest_of_the_pass() {
    let e = start_exec(ExecOptions::default()).await;
    let (id, hash) = downloading_episode(&e, 4, "STP").await;
    // A queued download whose stored row cannot be read: submitting fails on every pass.
    e.state
        .store
        .blocking(|c| {
            c.execute(
                "INSERT INTO grabs (id, media_id, target, release_ref, info_hash, title, category, save_path, remove_completed, remove_failed, origin, payload_kind, payload, state, active, next_attempt_at, created_at, updated_at) VALUES ('g_unreadable', 'not-a-media-id', 'not-a-media-id', 'r', ?1, 't', 'um-tv', '/x', 0, 0, 'auto', 'magnet', x'00', 'queued', 1, '2000-01-01T00:00:00Z', '2000-01-01T00:00:00Z', '2000-01-01T00:00:00Z')",
                ["0".repeat(40)],
            )?;
            Ok(())
        })
        .unwrap();
    e.complete(&hash);
    // Late enough that every scheduled task is due again.
    let report = e
        .tick_at(OffsetDateTime::now_utc() + Duration::from_secs(2 * 86_400))
        .await;
    // Poll and import ran after the failed submit, and the scheduled tasks after them.
    let g = e.grab_row(&id);
    assert_eq!(g.state, "imported", "{:?}", g.last_error);
    for task in ["downloads", "requests", "prune", "bin"] {
        assert!(report.tasks.iter().any(|t| t == task), "{task}: {report:?}");
    }
    let (status, message): (String, String) = e
        .state
        .store
        .blocking(|c| {
            Ok(c.query_row(
                "SELECT last_status, last_message FROM tasks WHERE name = 'downloads'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!(status, "failed");
    assert!(message.contains("submit"), "{message}");
}

/// A pass whose add of the episode's torrent the client holds open (as the engine does while
/// a magnet's metadata arrives), and the grab cancelled meanwhile. Returns the grab, the
/// hash, the gate that lets the add go on, and the pass.
async fn cancelled_during_its_add(
    e: &Exec,
    ep: u16,
) -> (
    String,
    String,
    std::sync::Arc<tokio::sync::Semaphore>,
    tokio::task::JoinHandle<Result<(), String>>,
) {
    cancelled_during_its_add_at(e, ep, OffsetDateTime::now_utc()).await
}

/// `cancelled_during_its_add`, for a pass that started at `at`.
async fn cancelled_during_its_add_at(
    e: &Exec,
    ep: u16,
    at: OffsetDateTime,
) -> (
    String,
    String,
    std::sync::Arc<tokio::sync::Semaphore>,
    tokio::task::JoinHandle<Result<(), String>>,
) {
    let title = format!("Slow.Horses.S01E{ep:02}.1080p.WEB-DL.x264-HLD");
    let (hash, r) = e.publish(
        &title,
        &title,
        vec![(format!("{title}.mkv"), mkv(1))],
        1.5,
        false,
    );
    e.search_results(&format!("Slow Horses S01E{ep:02}"), vec![r]);
    let (s, v, text) = e
        .json(e.post("/api/v1/plans").json(&json!({ "media_id": format!("episode:tvdb:372264:1:{ep}"), "execute": true, "replan": true })))
        .await;
    assert_eq!(s, 201, "{text}");
    let id = v["plan"]["execution"]["grabs"][0]
        .as_str()
        .unwrap_or_else(|| panic!("{text}"))
        .to_string();
    // Due for a pass dated `at`.
    let gid = id.clone();
    e.state
        .store
        .blocking(move |c| {
            c.execute(
                "UPDATE grabs SET next_attempt_at = '1970-01-01T00:00:00Z' WHERE id = ?1",
                [gid],
            )?;
            Ok(())
        })
        .unwrap();
    let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    e.fake.lock().unwrap().hold_add = Some(gate.clone());
    let state = e.state.clone();
    let pass = tokio::spawn(async move {
        arr::worker::tick(&state, at)
            .await
            .map(|_| ())
            .map_err(|e| format!("{e:#}"))
    });
    let held = || e.fake.lock().unwrap().log.iter().any(|l| l == "add held");
    for _ in 0..1000 {
        if held() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(held(), "the add reached the client");

    // The cancel is answered while the add still waits: the grab lock is not held for it.
    let (s, v, text) = tokio::time::timeout(
        Duration::from_secs(10),
        e.json(
            e.post(&format!("/api/v1/queue/{id}/cancel"))
                .json(&json!({})),
        ),
    )
    .await
    .expect("the cancel is answered during the add");
    assert_eq!(
        (s, v["grab"]["state"].as_str()),
        (200, Some("cancelled")),
        "{text}"
    );
    assert!(!pass.is_finished());
    e.fake.lock().unwrap().hold_add = None;
    (id, hash, gate, pass)
}

#[tokio::test]
async fn a_cancel_while_an_add_waits_is_answered_and_the_late_torrent_is_removed() {
    let e = start_exec(ExecOptions::default()).await;
    let (id, hash, gate, pass) = cancelled_during_its_add(&e, 5).await;
    // The add then completes: its torrent is removed again and nothing is recorded.
    gate.add_permits(1);
    pass.await.unwrap().unwrap();
    let g = e.grab_row(&id);
    assert_eq!((g.state.as_str(), g.active), ("cancelled", false));
    assert!(g.submitted_at.is_none(), "{:?}", g.submitted_at);
    let f = e.fake.lock().unwrap();
    assert!(
        f.log.iter().any(|l| l == &format!("delete {hash}")),
        "{:?}",
        f.log
    );
    assert!(
        !f.torrents.contains_key(&hash),
        "the late torrent is not left behind"
    );
}

#[tokio::test]
async fn a_late_torrent_the_client_could_not_be_asked_about_is_removed_once_it_answers() {
    let e = start_exec(ExecOptions::default()).await;
    let (id, hash, gate, pass) = cancelled_during_its_add(&e, 6).await;
    // The client takes the add, then stops answering: the torrent cannot be checked.
    e.fake.lock().unwrap().down_after_add = true;
    gate.add_permits(1);
    pass.await.unwrap().unwrap();
    assert!(e.fake.lock().unwrap().torrents.contains_key(&hash));
    // Once it answers again, a later pass removes the torrent.
    e.fake.lock().unwrap().down = false;
    e.tick().await;
    let g = e.grab_row(&id);
    assert_eq!((g.state.as_str(), g.active), ("cancelled", false));
    assert!(
        !e.fake.lock().unwrap().torrents.contains_key(&hash),
        "the late torrent is removed once the client answers"
    );
}

#[tokio::test]
async fn a_late_add_the_client_lists_only_later_is_still_removed() {
    let e = start_exec(ExecOptions::default()).await;
    let (id, hash, gate, pass) = cancelled_during_its_add(&e, 2).await;
    // The client takes the add but does not list it yet: its absence proves nothing.
    e.fake.lock().unwrap().hide_adds = true;
    gate.add_permits(1);
    pass.await.unwrap().unwrap();
    // The torrent then shows up: a later pass removes it.
    {
        let mut f = e.fake.lock().unwrap();
        f.hide_adds = false;
        let t = f.hidden.remove(&hash).expect("the add was taken");
        f.torrents.insert(hash.clone(), t);
    }
    e.tick().await;
    let g = e.grab_row(&id);
    assert_eq!((g.state.as_str(), g.active), ("cancelled", false));
    assert!(
        !e.fake.lock().unwrap().torrents.contains_key(&hash),
        "the late torrent is removed once the client lists it"
    );
    // Once it is gone, nothing more is tried.
    let lease: Option<String> = e
        .state
        .store
        .blocking(move |c| {
            Ok(
                c.query_row("SELECT lease_owner FROM grabs WHERE id = ?1", [id], |r| {
                    r.get(0)
                })?,
            )
        })
        .unwrap();
    assert_eq!(lease, None);
}

#[tokio::test]
async fn a_late_add_never_removes_the_torrent_of_a_newer_download() {
    let e = start_exec(ExecOptions::default()).await;
    let (id, hash, gate, pass) = cancelled_during_its_add(&e, 4).await;
    // The same torrent is asked for again before the cancelled add finishes.
    let (s, v, text) = e
        .json(e.post("/api/v1/plans").json(
            &json!({ "media_id": "episode:tvdb:372264:1:4", "execute": true, "replan": true }),
        ))
        .await;
    assert_eq!(s, 201, "{text}");
    let newer = v["plan"]["execution"]["grabs"][0]
        .as_str()
        .unwrap_or_else(|| panic!("{text}"))
        .to_string();
    assert_ne!(newer, id);
    assert_eq!(e.grab_row(&newer).info_hash, hash, "{text}");
    gate.add_permits(1);
    pass.await.unwrap().unwrap();
    let f = e.fake.lock().unwrap();
    assert!(
        !f.log.iter().any(|l| l == &format!("delete {hash}")),
        "{:?}",
        f.log
    );
    assert!(
        f.torrents.contains_key(&hash),
        "the newer download keeps it"
    );
}

#[tokio::test]
async fn a_slow_pass_still_gives_a_late_add_its_full_grace_period() {
    let e = start_exec(ExecOptions::default()).await;
    // The pass began an hour ago (slow reads before this add, a long wait for metadata).
    let at = OffsetDateTime::now_utc() - time::Duration::hours(1);
    let (_id, hash, gate, pass) = cancelled_during_its_add_at(&e, 2, at).await;
    e.fake.lock().unwrap().hide_adds = true;
    gate.add_permits(1);
    pass.await.unwrap().unwrap();
    // A pass now, with the torrent still not listed, keeps watching for it.
    e.tick().await;
    {
        let mut f = e.fake.lock().unwrap();
        f.hide_adds = false;
        let t = f.hidden.remove(&hash).expect("the add was taken");
        f.torrents.insert(hash.clone(), t);
    }
    e.tick().await;
    assert!(
        !e.fake.lock().unwrap().torrents.contains_key(&hash),
        "the late torrent is removed once the client lists it"
    );
}

/// With one download slot, two adds waiting for an answer fill the engine's hard limit. They
/// are settled first, however many queued grabs wait for a slot beside them: those of the same
/// second, or older ones put back in the queue.
#[tokio::test]
async fn adds_awaiting_an_answer_are_settled_before_a_full_queue_is_looked_at() {
    for queued_at in ["2026-01-02T00:00:00Z", "2026-01-01T00:00:00Z"] {
        let mut e = start_exec(ExecOptions {
            library: false,
            ..Default::default()
        })
        .await;
        let path = e.dir.join("config.toml");
        let text = std::fs::read_to_string(&path).unwrap();
        let one = text.replace("[embedded]\n", "[embedded]\nmax_active_downloads = 1\n");
        assert_ne!(one, text);
        std::fs::write(&path, one).unwrap();
        e.restart().await;
        let save = e.fake.lock().unwrap().save_path.clone();
        for n in 0..22 {
            let (state, at) = if n < 20 {
                ("queued", queued_at)
            } else {
                ("unconfirmed", "2026-01-02T00:00:00Z")
            };
            let (hash, save2) = (format!("{n:040x}"), save.clone());
            if state == "unconfirmed" {
                // The client took the add: it only has to be asked.
                e.fake.lock().unwrap().torrents.insert(
                    hash.clone(),
                    arr::client::fake::FakeTorrent {
                        hash: hash.clone(),
                        name: "t".into(),
                        category: "um-movies".into(),
                        tags: "unified-media".into(),
                        save_path: save.clone(),
                        state: "downloading".into(),
                        progress: 0.0,
                        files: vec![],
                        ratio: 0.0,
                        ratio_limit: -2.0,
                        seeding_time: 0,
                        seeding_time_limit: -2,
                        priorities: vec![],
                        speed: 0,
                    },
                );
            }
            e.state
                .store
                .blocking(move |c| {
                    c.execute(
                        "INSERT INTO grabs (id, media_id, target, release_ref, info_hash, title, category, save_path, remove_completed, remove_failed, origin, payload_kind, payload, state, active, next_attempt_at, created_at, updated_at) VALUES (?1, 'movie:tmdb:603', 'movie:tmdb:603', ?1, ?2, 't', 'um-movies', ?3, 0, 0, 'automatic', 'magnet', CAST('magnet:?xt=urn:btih:' || ?2 AS BLOB), ?4, 1, ?5, ?5, ?5)",
                        [format!("g_{n:02}"), hash, save2, state.into(), at.into()],
                    )?;
                    Ok(())
                })
                .unwrap();
        }
        e.tick().await;
        for n in 0..22 {
            let g = e.grab_row(&format!("g_{n:02}"));
            let want = if n < 20 { "queued" } else { "downloading" };
            assert_eq!(
                g.state, want,
                "{n}, queued at {queued_at}: {:?}",
                g.last_error
            );
        }
    }
}

#[tokio::test]
async fn a_client_error_that_went_away_does_not_count_against_a_later_one() {
    let e = start_exec(ExecOptions::default()).await;
    let (id, hash) = downloading_episode(&e, 2, "BLIP").await;
    let t0 = OffsetDateTime::now_utc();
    let min = |m: u64| t0 + Duration::from_secs(m * 60);
    e.set_state(&hash, "error", 0.2);
    e.tick_at(min(0)).await;
    assert!(e.grab_row(&id).problem_since.is_some());
    // The error clears, but nothing arrives for a while (no peers): no trouble of the client's.
    e.set_state(&hash, "stalledDL", 0.2);
    e.tick_at(min(1)).await;
    e.tick_at(min(40)).await;
    let g = e.grab_row(&id);
    assert_eq!(
        (g.state.as_str(), g.problem_since),
        ("downloading", None),
        "{:?}",
        g.last_error
    );
    // A later error starts its own half hour.
    e.set_state(&hash, "error", 0.2);
    e.tick_at(min(41)).await;
    assert_eq!(e.grab_row(&id).state, "downloading");
    // Time in which the client did not answer is not part of it.
    e.fake.lock().unwrap().down = true;
    e.tick_at(min(42)).await;
    e.fake.lock().unwrap().down = false;
    e.tick_at(min(100)).await;
    assert_eq!(e.grab_row(&id).state, "downloading");
    e.tick_at(min(131)).await;
    let g = e.grab_row(&id);
    assert_eq!(
        (g.state.as_str(), g.failure.as_deref()),
        ("failed", Some("client_error"))
    );
}

#[tokio::test]
async fn another_kind_of_client_problem_starts_its_own_half_hour() {
    let e = start_exec(ExecOptions::default()).await;
    let (id, hash) = downloading_episode(&e, 2, "KIND").await;
    let t0 = OffsetDateTime::now_utc();
    let min = |m: u64| t0 + Duration::from_secs(m * 60);
    e.tick_at(t0).await;
    assert!(e.grab_row(&id).stalled_since.is_some());
    e.set_state(&hash, "missingFiles", 0.2);
    e.tick_at(min(0)).await;
    assert!(e.grab_row(&id).stalled_since.is_none(), "not a stall");
    e.tick_at(min(29)).await;
    e.set_state(&hash, "error", 0.2);
    e.tick_at(min(30)).await;
    assert_eq!(e.grab_row(&id).state, "downloading", "an error just now");
    // Out of the client for one poll, it has no problem there.
    let t = e.fake.lock().unwrap().torrents.remove(&hash).unwrap();
    e.tick_at(min(40)).await;
    e.fake.lock().unwrap().torrents.insert(hash.clone(), t);
    e.tick_at(min(41)).await;
    e.tick_at(min(61)).await;
    assert_eq!(e.grab_row(&id).state, "downloading");
    e.tick_at(min(72)).await;
    let g = e.grab_row(&id);
    assert_eq!(
        (g.state.as_str(), g.failure.as_deref()),
        ("failed", Some("client_error"))
    );
}

/// Three downloads that are going: as many as the engine takes at once by default.
async fn three_going(e: &Exec) -> Vec<(String, String)> {
    let mut going = vec![];
    for ep in [2, 4, 5] {
        going.push(downloading_episode(e, ep, "SLOT").await);
    }
    going
}

/// One more, after a worker pass.
async fn one_more(e: &Exec) -> String {
    let title = "Slow.Horses.S01E06.1080p.WEB-DL.x264-SLOT";
    let (_, r) = e.publish(
        title,
        title,
        vec![(format!("{title}.mkv"), mkv(1))],
        1.5,
        false,
    );
    e.search_results("Slow Horses S01E06", vec![r]);
    let (s, v, text) = e
        .json(e.post("/api/v1/plans").json(
            &json!({ "media_id": "episode:tvdb:372264:1:6", "execute": true, "replan": true }),
        ))
        .await;
    assert_eq!(s, 201, "{text}");
    let id = v["plan"]["execution"]["grabs"][0].as_str().unwrap();
    e.tick().await;
    id.to_string()
}

async fn act(e: &Exec, id: &str, action: &str) {
    let (s, _, text) = e
        .json(e.post(&format!("/api/v1/queue/{id}/{action}")))
        .await;
    assert_eq!(s, 200, "{text}");
}

#[tokio::test]
async fn a_paused_download_lets_the_next_one_start() {
    let e = start_exec(ExecOptions::default()).await;
    let going = three_going(&e).await;
    let next = one_more(&e).await;
    assert_eq!(e.grab_row(&next).state, "queued", "three are going");
    act(&e, &going[0].0, "pause").await;
    e.tick().await;
    assert_eq!(e.grab_row(&next).state, "downloading");
}

#[tokio::test]
async fn a_resumed_download_counts_at_once() {
    let e = start_exec(ExecOptions::default()).await;
    let going = three_going(&e).await;
    act(&e, &going[0].0, "pause").await;
    e.tick().await;
    assert_eq!(
        e.grab_row(&going[0].0).client_state.as_deref(),
        Some("paused")
    );
    act(&e, &going[0].0, "resume").await;
    let next = one_more(&e).await;
    assert_eq!(e.grab_row(&next).state, "queued", "three are going");
}

#[tokio::test]
async fn a_finished_download_that_waits_for_its_check_lets_the_next_one_start() {
    let e = start_exec(ExecOptions::default()).await;
    let going = three_going(&e).await;
    e.set_state(&going[0].1, "checkingUP", 1.0);
    e.tick().await;
    assert_eq!(e.grab_row(&going[0].0).state, "downloading");
    let next = one_more(&e).await;
    assert_eq!(e.grab_row(&next).state, "downloading");
}
