//! Completed/failed download cleanup (native removeCompletedDownloads/removeFailedDownloads):
//! only owned, confined, journaled download data, only after a verified import and a met
//! share limit; library files always intact; crash-safe at the removal boundary.
#![recursion_limit = "256"]

mod common;

use common::*;
use serde_json::json;
use std::path::PathBuf;
use std::time::Duration;

struct Imported {
    id: String,
    hash: String,
    dest: PathBuf,
    source: PathBuf,
}

const NAME: &str = "The.Matrix.1999.1080p.WEB-DL.x264-UM";

async fn imported_movie(e: &Exec) -> Imported {
    let files = vec![
        (format!("{NAME}.mkv"), mkv(2)),
        ("Sample/sample.mkv".to_string(), mkv(1)),
    ];
    let (hash, r) = e.publish(NAME, NAME, files, 8.0, false);
    e.search_results("The Matrix 1999", vec![r]);
    let (s, v, text) = e
        .json(
            e.post("/api/v1/plans")
                .json(&json!({ "media_id": "movie:tmdb:603", "execute": true })),
        )
        .await;
    assert_eq!(s, 201, "{text}");
    let id = v["plan"]["execution"]["grabs"][0]
        .as_str()
        .unwrap()
        .to_string();
    e.tick().await;
    e.complete(&hash);
    e.tick().await;
    let g = e.grab_row(&id);
    assert_eq!(g.state, "imported", "{:?}", g.last_error);
    Imported {
        id,
        hash,
        dest: e.movies.join(format!("The Matrix (1999)/{NAME}.mkv")),
        source: e.downloads.join(format!("{NAME}/{NAME}.mkv")),
    }
}

async fn assert_library_intact(i: &Imported) {
    assert!(i.dest.is_file(), "library file kept");
    assert!(playable(&i.dest).await, "library file still playable");
}

#[cfg(unix)] // Unix permissions or symlinks
#[tokio::test]
async fn ownership_moves_and_symlinks_refuse_cleanup() {
    // Category changed by the user: treated as user-managed.
    let e = start_exec(ExecOptions::default()).await;
    let i = imported_movie(&e).await;
    e.seeded(&i.hash, 3.0, 9000, true);
    e.fake
        .lock()
        .unwrap()
        .torrents
        .get_mut(&i.hash)
        .unwrap()
        .category = "mine".into();
    e.tick().await;
    let g = e.grab_row(&i.id);
    assert_eq!(g.cleanup, "blocked");
    assert!(g.cleanup_detail.unwrap().contains("user-managed"));
    assert!(i.source.exists() && e.fake.lock().unwrap().torrents.contains_key(&i.hash));
    let (_, v, _) = e.json(e.get(&format!("/api/v1/queue/{}", i.id))).await;
    assert_eq!(v["grab"]["status"], "cleanup_blocked");
    assert_library_intact(&i).await;

    // Moved by the user to another directory.
    let e = start_exec(ExecOptions::default()).await;
    let i = imported_movie(&e).await;
    e.seeded(&i.hash, 3.0, 9000, true);
    e.fake
        .lock()
        .unwrap()
        .torrents
        .get_mut(&i.hash)
        .unwrap()
        .save_path = format!("{}/elsewhere", arr::paths::client_form(&e.downloads));
    e.tick().await;
    let g = e.grab_row(&i.id);
    assert_eq!(g.cleanup, "blocked");
    assert!(
        g.cleanup_detail.unwrap().contains("moved"),
        "{:?}",
        e.grab_row(&i.id).cleanup_detail
    );
    assert!(i.source.exists());

    // A directory inside the download replaced by a symlink into the library.
    let e = start_exec(ExecOptions::default()).await;
    let i = imported_movie(&e).await;
    e.seeded(&i.hash, 3.0, 9000, true);
    let sample_dir = e.downloads.join(format!("{NAME}/Sample"));
    std::fs::remove_dir_all(&sample_dir).unwrap();
    std::os::unix::fs::symlink(e.movies.join("The Matrix (1999)"), &sample_dir).unwrap();
    e.tick().await;
    let g = e.grab_row(&i.id);
    assert_eq!(g.cleanup, "blocked", "{:?}", g.cleanup_detail);
    assert!(g.cleanup_detail.unwrap().contains("symbolic link"));
    assert!(
        e.fake.lock().unwrap().torrents.contains_key(&i.hash),
        "the client was never asked to delete"
    );
    assert_library_intact(&i).await;
    // Retry re-evaluates (still blocked while the link exists).
    let (s, v, _) = e
        .json(e.post(&format!("/api/v1/queue/{}/retry", i.id)))
        .await;
    assert_eq!((s, v["action"].as_str()), (200, Some("cleanup")));
}

#[tokio::test]
async fn restart_at_the_removal_boundary_finishes_cleanup_and_never_redownloads() {
    let mut e = start_exec(ExecOptions::default()).await;
    let i = imported_movie(&e).await;
    e.seeded(&i.hash, 2.5, 9000, true);
    // Boundary 1: removal journaled, crash before the client was asked.
    let files = json!([{ "path": i.source, "size": std::fs::metadata(&i.source).unwrap().len(), "ino": ino(&i.source) }]).to_string();
    let (id, f2) = (i.id.clone(), files.clone());
    e.state
        .store
        .blocking(move |c| Ok(c.execute("UPDATE grabs SET cleanup = 'removing', cleanup_files = ?2, cleanup_at = '2026-01-01T00:00:00Z' WHERE id = ?1", rusqlite::params![id, f2])?))
        .unwrap();
    e.restart().await;
    e.tick().await; // still present and ours: asked again
    assert!(!e.fake.lock().unwrap().torrents.contains_key(&i.hash));
    e.tick().await; // gone: finished
    let g = e.grab_row(&i.id);
    assert_eq!(
        (g.state.as_str(), g.cleanup.as_str(), g.active),
        ("imported", "cleaned", false),
        "{:?}",
        g.cleanup_detail
    );
    assert!(!i.source.exists());
    assert_library_intact(&i).await;

    // Boundary 2: the client removed the torrent but its data was not deleted (crash in
    // between): our own confined deletion finishes it on restart.
    let mut e = start_exec(ExecOptions::default()).await;
    let i = imported_movie(&e).await;
    let files = json!([{ "path": i.source, "size": std::fs::metadata(&i.source).unwrap().len(), "ino": ino(&i.source) }]).to_string();
    let id = i.id.clone();
    e.state
        .store
        .blocking(move |c| Ok(c.execute("UPDATE grabs SET cleanup = 'removing', cleanup_files = ?2, cleanup_at = '2026-01-01T00:00:00Z' WHERE id = ?1", rusqlite::params![id, files])?))
        .unwrap();
    e.fake.lock().unwrap().torrents.remove(&i.hash);
    e.restart().await;
    let report = e.tick().await;
    assert!(report.tasks.contains(&"downloads".to_string()));
    let g = e.grab_row(&i.id);
    assert_eq!(
        (g.state.as_str(), g.cleanup.as_str()),
        ("imported", "cleaned"),
        "{:?}",
        g.cleanup_detail
    );
    assert!(!i.source.exists(), "journaled file removed by us");
    assert!(
        e.downloads
            .join(format!("{NAME}/Sample/sample.mkv"))
            .exists(),
        "untracked by the journal: left alone"
    );
    assert_library_intact(&i).await;
    // Nothing treats the vanished torrent as a failed download or re-grabs.
    e.tick_at(time::OffsetDateTime::now_utc() + Duration::from_secs(3600))
        .await;
    assert_eq!(e.grab_row(&i.id).state, "imported");
    assert_eq!(e.fake.lock().unwrap().add_fields.len(), 1);
    let (_, v, _) = e.json(e.get("/api/v1/blocklist")).await;
    assert!(v["items"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn disabled_flags_keep_downloads() {
    // Native flags off.
    let e = start_exec(ExecOptions {
        download_extra: "remove_completed = false\n".into(),
        ..Default::default()
    })
    .await;
    let i = imported_movie(&e).await;
    let g = e.grab_row(&i.id);
    assert_eq!(g.cleanup, "disabled");
    assert!(!g.remove_completed);
    e.seeded(&i.hash, 5.0, 99999, true);
    e.tick().await;
    assert!(i.source.exists() && e.fake.lock().unwrap().torrents.contains_key(&i.hash));
    let (_, v, _) = e.json(e.get(&format!("/api/v1/queue/{}", i.id))).await;
    assert_eq!(v["grab"]["status"], "imported");
    assert_eq!(v["grab"]["cleanup"]["state"], "disabled");

    // Operator kill switch.
    let e = start_exec(ExecOptions {
        cleanup: false,
        ..Default::default()
    })
    .await;
    let i = imported_movie(&e).await;
    assert_eq!(e.grab_row(&i.id).cleanup, "disabled");
    e.seeded(&i.hash, 5.0, 99999, true);
    e.tick().await;
    assert!(i.source.exists());
    let (_, v, _) = e.json(e.get("/api/v1/capabilities")).await;
    let cap = v["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "embedded_download_cleanup")
        .unwrap()
        .clone();
    assert_eq!(cap["configured"], false);
}

#[tokio::test]
async fn unlimited_or_unknown_share_limits_keep_seeding() {
    let e = start_exec(ExecOptions::default()).await;
    let i = imported_movie(&e).await;
    // The user set the torrent to unlimited and paused it: never removed automatically.
    {
        let mut q = e.fake.lock().unwrap();
        let t = q.torrents.get_mut(&i.hash).unwrap();
        t.ratio_limit = -1.0;
        t.seeding_time_limit = -1;
    }
    e.seeded(&i.hash, 7.0, 999999, true);
    e.tick().await;
    assert!(i.source.exists());
    assert!(
        e.grab_row(&i.id)
            .cleanup_detail
            .unwrap()
            .contains("no share limit applies")
    );
    // Global limits: enabled at ratio 1.5 but the indexer goal (2.0) is not met yet.
    {
        let mut q = e.fake.lock().unwrap();
        q.ratio_limit = Some(1.5);
        let t = q.torrents.get_mut(&i.hash).unwrap();
        t.ratio_limit = -2.0;
        t.seeding_time_limit = -2;
    }
    e.seeded(&i.hash, 1.6, 999999, true);
    e.tick().await;
    assert!(i.source.exists());
    assert!(
        e.grab_row(&i.id)
            .cleanup_detail
            .unwrap()
            .contains("indexer seed goal"),
        "{:?}",
        e.grab_row(&i.id).cleanup_detail
    );
    e.seeded(&i.hash, 2.0, 999999, true);
    e.tick().await;
    e.tick().await;
    assert_eq!(e.grab_row(&i.id).cleanup, "cleaned");
    assert_library_intact(&i).await;
}

#[tokio::test]
async fn failed_download_cleanup_keeps_blocklist_and_retry_choice() {
    let e = start_exec(ExecOptions::default()).await;
    let (hash, r) = e.publish(
        NAME,
        NAME,
        vec![(format!("{NAME}.mkv"), mkv(2))],
        8.0,
        false,
    );
    let (_, alt) = e.publish(
        "The.Matrix.1999.1080p.WEB-DL.x264-ALT",
        "alt",
        vec![("The.Matrix.1999.1080p.WEB-DL.x264-ALT.mkv".into(), mkv(3))],
        8.0,
        false,
    );
    let mut r = r;
    r["seeders"] = json!(90); // ranked first
    e.search_results("The Matrix 1999", vec![r, alt]);
    let (_, v, _) = e
        .json(
            e.post("/api/v1/plans")
                .json(&json!({ "media_id": "movie:tmdb:603", "execute": true })),
        )
        .await;
    let id = v["plan"]["execution"]["grabs"][0]
        .as_str()
        .unwrap()
        .to_string();
    let t0 = time::OffsetDateTime::now_utc();
    e.tick_at(t0).await;
    // Partially downloaded data exists, then it stalls for longer than the stall timeout.
    // (single-file torrent: the data lives directly in the save path)
    std::fs::write(e.downloads.join(format!("{NAME}.mkv")), b"partial").unwrap();
    std::fs::write(e.downloads.join("someone-elses.mkv"), b"untracked").unwrap();
    e.set_state(&hash, "stalledDL", 0.3);
    e.tick_at(t0 + Duration::from_secs(60)).await; // progress since the last poll
    e.tick_at(t0 + Duration::from_secs(90)).await; // no progress: the stall timer starts
    e.tick_at(t0 + Duration::from_secs(60 + 13 * 3600)).await; // beyond the 12 h stall timeout
    let g = e.grab_row(&id);
    assert_eq!(
        (g.state.as_str(), g.failure.as_deref(), g.retry.as_deref()),
        ("failed", Some("stalled"), Some("research")),
        "{:?}",
        g.last_error
    );
    // Incomplete failed download: removed with its data (journaled), blocklist kept.
    e.tick_at(t0 + Duration::from_secs(60 + 13 * 3600 + 5))
        .await;
    e.tick_at(t0 + Duration::from_secs(60 + 13 * 3600 + 10))
        .await;
    let g = e.grab_row(&id);
    assert_eq!(g.cleanup, "cleaned", "{:?}", g.cleanup_detail);
    assert!(
        !e.downloads.join(format!("{NAME}.mkv")).exists(),
        "tracked partial data removed"
    );
    assert!(
        e.downloads.join("someone-elses.mkv").exists(),
        "untracked data untouched"
    );
    let (_, v, _) = e
        .json(e.get("/api/v1/blocklist?media_id=movie:tmdb:603"))
        .await;
    let items = v["items"].as_array().unwrap().clone();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["reason"], "stalled");
    // The re-search ran (command) and grabbed the alternative, never the blocklisted release.
    let (_, v, _) = e.json(e.get("/api/v1/commands")).await;
    assert!(
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "search" && c["media_id"] == "movie:tmdb:603")
    );
    let (_, v, _) = e.json(e.get("/api/v1/queue")).await;
    let active: Vec<_> = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|g| g["active"] == true)
        .collect();
    assert_eq!(active.len(), 1, "{v}");
    assert!(active[0]["title"].as_str().unwrap().ends_with("-ALT"));
}

#[tokio::test]
async fn explicit_removal_needs_met_seed_goal_or_override() {
    let e = start_exec(ExecOptions::default()).await;
    let i = imported_movie(&e).await;
    // Default cancel keeps everything.
    let (s, v, _) = e
        .json(e.post(&format!("/api/v1/queue/{}/cancel", i.id)))
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["grab"]["cleanup"]["state"], "kept");
    assert!(i.source.exists() && e.fake.lock().unwrap().torrents.contains_key(&i.hash));
    // Explicit data removal while the goal is unmet: refused, actionable.
    let (s, v, _) = e
        .json(
            e.post(&format!("/api/v1/queue/{}/cancel", i.id))
                .json(&json!({ "remove": "torrent_and_data" })),
        )
        .await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (409, Some("seed_criteria_unmet")),
        "{v}"
    );
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("ignore_seed_criteria")
    );
    // Override: removes only our torrent and its tracked data.
    let (s, v, _) = e
        .json(
            e.post(&format!("/api/v1/queue/{}/cancel", i.id))
                .json(&json!({ "remove": "torrent_and_data", "ignore_seed_criteria": true })),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    assert!(!e.fake.lock().unwrap().torrents.contains_key(&i.hash));
    e.tick().await;
    assert_eq!(e.grab_row(&i.id).cleanup, "cleaned");
    assert!(!i.source.exists());
    assert_library_intact(&i).await;
    // Unknown body fields are rejected.
    let (s, _, _) = e
        .json(
            e.post(&format!("/api/v1/queue/{}/cancel", i.id))
                .json(&json!({ "delete_everything": true })),
        )
        .await;
    assert_eq!(s, 422);
}

#[tokio::test]
async fn a_retried_removal_of_a_moved_torrent_is_blocked_and_deletes_nothing() {
    let e = start_exec(ExecOptions::default()).await;
    let i = imported_movie(&e).await;
    e.seeded(&i.hash, 2.5, 9000, true);
    // Removal journaled and asked for long ago; the torrent is still there, and has since been
    // moved to another directory.
    let files = json!([{ "path": i.source, "size": std::fs::metadata(&i.source).unwrap().len(), "ino": ino(&i.source) }]).to_string();
    let id = i.id.clone();
    e.state
        .store
        .blocking(move |c| Ok(c.execute("UPDATE grabs SET cleanup = 'removing', cleanup_files = ?2, cleanup_at = '2026-01-01T00:00:00Z' WHERE id = ?1", rusqlite::params![id, files])?))
        .unwrap();
    e.fake
        .lock()
        .unwrap()
        .torrents
        .get_mut(&i.hash)
        .unwrap()
        .save_path = format!("{}/elsewhere", arr::paths::client_form(&e.downloads));
    e.tick().await;
    let g = e.grab_row(&i.id);
    assert_eq!(g.cleanup, "blocked", "{:?}", g.cleanup_detail);
    assert!(
        g.cleanup_detail.as_deref().unwrap_or("").contains("moved"),
        "{:?}",
        g.cleanup_detail
    );
    {
        let f = e.fake.lock().unwrap();
        assert!(
            !f.log.iter().any(|l| l == &format!("delete {}", i.hash)),
            "the client was never asked to delete it: {:?}",
            f.log
        );
        assert!(f.torrents.contains_key(&i.hash));
    }
    assert_library_intact(&i).await;
}

#[tokio::test]
async fn downloads_that_keep_seeding_do_not_hold_back_the_cleanup_of_others() {
    let e = start_exec(ExecOptions::default()).await;
    let i = imported_movie(&e).await;
    // A hundred older downloads still seeding toward their goal (a torrent of their own).
    let other = "ab".repeat(20);
    {
        let mut f = e.fake.lock().unwrap();
        let mut t = f.torrents[&i.hash].clone();
        t.hash = other.clone();
        f.torrents.insert(other.clone(), t);
    }
    let (id, o) = (i.id.clone(), other.clone());
    e.state
        .store
        .blocking(move |c| {
            for n in 0..100 {
                c.execute_batch("DROP TABLE IF EXISTS temp.copy")?;
                c.execute(
                    "CREATE TEMP TABLE copy AS SELECT * FROM grabs WHERE id = ?1",
                    [&id],
                )?;
                c.execute(
                    "UPDATE temp.copy SET id = ?1, info_hash = ?2, cleanup_detail = NULL",
                    rusqlite::params![format!("g_old_{n:03}"), o],
                )?;
                c.execute_batch("INSERT INTO grabs SELECT * FROM temp.copy")?;
            }
            Ok(())
        })
        .unwrap();
    // Each was looked at once (its reason recorded), long ago; the reason has not changed
    // since, so nothing moves them along.
    e.tick().await;
    e.state
        .store
        .blocking(|c| {
            Ok(c.execute(
                "UPDATE grabs SET updated_at = '2000-01-01T00:00:00Z', cleanup_detail = (SELECT cleanup_detail FROM grabs WHERE id = 'g_old_000') WHERE id LIKE 'g_old_%'",
                [],
            )?)
        })
        .unwrap();
    assert!(e.grab_row("g_old_000").cleanup_detail.is_some());
    // The newer download meets its goal: a later pass removes it.
    e.seeded(&i.hash, 2.5, 9000, true);
    for _ in 0..3 {
        e.tick().await;
    }
    let g = e.grab_row(&i.id);
    assert!(
        matches!(g.cleanup.as_str(), "removing" | "cleaned"),
        "{} {:?}",
        g.cleanup,
        g.cleanup_detail
    );
    assert!(!e.fake.lock().unwrap().torrents.contains_key(&i.hash));
    assert_eq!(e.grab_row("g_old_000").cleanup, "seeding");
}

/// Another grab of `of`'s torrent: its row copied as `id`, with `set` applied.
fn another_grab(e: &Exec, of: &str, id: &str, set: &str) {
    let (of, id, set) = (of.to_string(), id.to_string(), set.to_string());
    e.state
        .store
        .blocking(move |c| {
            c.execute_batch("DROP TABLE IF EXISTS temp.copy")?;
            c.execute(
                "CREATE TEMP TABLE copy AS SELECT * FROM grabs WHERE id = ?1",
                [&of],
            )?;
            c.execute(&format!("UPDATE temp.copy SET id = ?1, {set}"), [&id])?;
            c.execute_batch("INSERT INTO grabs SELECT * FROM temp.copy")?;
            // A finished one has its library files recorded too.
            c.execute_batch("DROP TABLE IF EXISTS temp.j")?;
            c.execute(
                "CREATE TEMP TABLE j AS SELECT * FROM import_journal WHERE grab_id = ?1 AND EXISTS (SELECT 1 FROM grabs WHERE id = ?2 AND state = 'imported')",
                [&of, &id],
            )?;
            c.execute("UPDATE temp.j SET grab_id = ?1, id = id + (SELECT MAX(id) FROM import_journal)", [&id])?;
            c.execute_batch("INSERT INTO import_journal SELECT * FROM temp.j")?;
            Ok(())
        })
        .unwrap();
}

/// Grabs the release of `id` once more, as a person picking it by hand does.
async fn grab_again(e: &Exec, id: &str) -> String {
    let g = e.grab_row(id);
    let link = e
        .state
        .store
        .blocking(|c| arr::downloads::load_link(c, &g.release_ref, Some(g.target)))
        .unwrap()
        .unwrap();
    let req = arr::downloads::EnqueueRequest {
        link,
        plan_id: None,
        origin: "interactive",
    };
    match arr::downloads::enqueue(&e.state, req).await {
        Ok(g) => g.id,
        Err(_) => panic!("refused"),
    }
}

const NEW: &str = "grb_ffffffffffffffffffffff01";
const OTHER: &str = "grb_ffffffffffffffffffffff02";
const DOWNLOADING: &str = "state = 'downloading', active = 1, cleanup = 'none', cleanup_detail = NULL, imported_at = NULL, completed_at = NULL, imported_files = 0";

async fn cancel(e: &Exec, id: &str, remove: &str) -> serde_json::Value {
    let (s, v, text) = e
        .json(
            e.post(&format!("/api/v1/queue/{id}/cancel"))
                .json(&json!({ "remove": remove, "ignore_seed_criteria": true })),
        )
        .await;
    assert_eq!(s, 200, "{text}");
    v
}

/// The client was asked neither to remove nor to stop the torrent, and its data is there.
fn assert_untouched(e: &Exec, i: &Imported) {
    let f = e.fake.lock().unwrap();
    assert!(f.torrents.contains_key(&i.hash), "{:?}", f.log);
    assert!(
        !f.log
            .iter()
            .any(|l| l.starts_with("delete") || l.starts_with("pause")),
        "{:?}",
        f.log
    );
    assert!(i.source.is_file(), "the download's data is kept");
}

#[tokio::test]
async fn cancelling_an_old_grab_leaves_the_torrent_a_newer_one_is_downloading() {
    for remove in ["keep", "torrent", "torrent_and_data"] {
        let e = start_exec(ExecOptions::default()).await;
        let i = imported_movie(&e).await;
        another_grab(&e, &i.id, NEW, DOWNLOADING);
        e.set_state(&i.hash, "downloading", 0.5);
        let v = cancel(&e, &i.id, remove).await;
        assert_untouched(&e, &i);
        let detail = v["grab"]["cleanup"]["detail"].as_str().unwrap();
        assert!(
            detail.contains("another download of the same torrent"),
            "{remove}: {detail}"
        );
        e.tick().await;
        assert_untouched(&e, &i);
        assert_eq!(e.grab_row(NEW).state, "downloading", "{remove}");
    }
}

#[tokio::test]
async fn cancelling_a_new_grab_leaves_the_torrent_an_older_one_still_seeds() {
    // Seeding toward a goal, and kept for good because clean-up was off when it was imported.
    for cleanup in ["seeding", "disabled"] {
        let e = start_exec(ExecOptions::default()).await;
        let i = imported_movie(&e).await;
        e.state
            .store
            .blocking(|c| Ok(c.execute("UPDATE grabs SET cleanup = ?1", [cleanup])?))
            .unwrap();
        another_grab(&e, &i.id, NEW, DOWNLOADING);
        let v = cancel(&e, NEW, "torrent_and_data").await;
        assert_eq!(v["grab"]["state"], "cancelled");
        let detail = v["grab"]["cleanup"]["detail"].as_str().unwrap();
        assert!(
            detail.contains("another download of the same torrent"),
            "{detail}"
        );
        e.tick().await;
        assert_untouched(&e, &i);
        assert_eq!(e.grab_row(&i.id).cleanup, cleanup);
        // The cancelled one holds nothing: the last download that uses the torrent can go.
        cancel(&e, &i.id, "torrent_and_data").await;
        e.tick().await;
        assert!(!i.source.exists(), "{cleanup}");
        assert!(!e.fake.lock().unwrap().torrents.contains_key(&i.hash));
        assert_library_intact(&i).await;
    }
}

#[tokio::test]
async fn two_finished_grabs_of_a_torrent_can_both_be_cancelled() {
    let e = start_exec(ExecOptions::default()).await;
    let i = imported_movie(&e).await;
    another_grab(&e, &i.id, OTHER, "cleanup = 'disabled'");
    cancel(&e, &i.id, "torrent_and_data").await;
    assert_untouched(&e, &i);
    cancel(&e, OTHER, "torrent_and_data").await;
    e.tick().await;
    assert!(!i.source.exists());
    assert!(!e.fake.lock().unwrap().torrents.contains_key(&i.hash));
}

#[tokio::test]
async fn clean_up_waits_until_every_grab_of_the_torrent_is_done_with_it() {
    let e = start_exec(ExecOptions::default()).await;
    let i = imported_movie(&e).await;
    // (ids on both sides of the first one's, so whichever is looked at first)
    another_grab(&e, &i.id, "a_other", "seed_ratio = 3.0");
    another_grab(&e, &i.id, "z_other", "seed_ratio = 3.0");
    e.seeded(&i.hash, 2.5, 9000, true);
    for _ in 0..2 {
        e.tick().await;
    }
    assert_untouched(&e, &i);
    let g = e.grab_row(&i.id);
    assert_eq!(g.cleanup, "seeding");
    let detail = g.cleanup_detail.unwrap();
    assert!(
        detail.contains("another download of the same torrent"),
        "{detail}"
    );
    // All goals met: removed once, and no grab is left blocked.
    e.seeded(&i.hash, 3.5, 9000, true);
    for _ in 0..3 {
        e.tick().await;
    }
    assert!(!i.source.exists());
    assert_library_intact(&i).await;
    for id in [i.id.as_str(), "a_other", "z_other"] {
        let g = e.grab_row(id);
        assert!(
            matches!(g.cleanup.as_str(), "cleaned" | "client_removed"),
            "{id}: {} {:?}",
            g.cleanup,
            g.cleanup_detail
        );
    }
}

#[tokio::test]
async fn a_download_is_not_removed_while_another_grabs_library_copy_is_missing() {
    let e = start_exec(ExecOptions::default()).await;
    let i = imported_movie(&e).await;
    // The other grab filed a copy of its own, which is gone: the download is its only source.
    another_grab(&e, &i.id, OTHER, "cleanup = 'seeding'");
    let gone = e.movies.join("gone.mkv");
    e.state
        .store
        .blocking(|c| {
            Ok(c.execute(
                "UPDATE import_journal SET dest = 'gone.mkv' WHERE grab_id = 'grb_ffffffffffffffffffffff02'",
                [],
            )?)
        })
        .unwrap();
    assert!(!gone.exists());
    e.seeded(&i.hash, 2.5, 9000, true);
    for _ in 0..3 {
        e.tick().await;
    }
    assert_untouched(&e, &i);
    // (whichever was looked at first says so; the other waits for it)
    let rows = [e.grab_row(&i.id), e.grab_row(OTHER)];
    let blocked: Vec<_> = rows.iter().filter(|g| g.cleanup == "blocked").collect();
    assert_eq!(blocked.len(), 1);
    let detail = blocked[0].cleanup_detail.as_deref().unwrap();
    assert!(detail.contains("gone.mkv is missing"), "{detail}");
}

#[tokio::test]
async fn a_removal_under_way_stops_when_the_torrent_is_grabbed_again() {
    let e = start_exec(ExecOptions::default()).await;
    let i = imported_movie(&e).await;
    let journal = |e: &Exec| {
        let files = json!([{ "path": i.source, "size": std::fs::metadata(&i.source).unwrap().len(), "ino": ino(&i.source) }]).to_string();
        let id = i.id.clone();
        e.state
            .store
            .blocking(move |c| Ok(c.execute("UPDATE grabs SET cleanup = 'removing', cleanup_files = ?2, cleanup_at = '2026-01-01T00:00:00Z' WHERE id = ?1", rusqlite::params![id, files])?))
            .unwrap();
    };
    // The client did not take the first request; the same torrent was grabbed again since.
    journal(&e);
    another_grab(&e, &i.id, NEW, DOWNLOADING);
    e.set_state(&i.hash, "downloading", 0.5);
    e.tick().await;
    assert_untouched(&e, &i);
    let g = e.grab_row(&i.id);
    assert_eq!(g.cleanup, "seeding");
    assert!(
        g.cleanup_detail
            .unwrap()
            .contains("another download of the same torrent")
    );
    // The torrent is out of the client for now, while the new grab still counts on it: its
    // files stay until that is settled.
    journal(&e);
    e.fake.lock().unwrap().torrents.remove(&i.hash);
    e.tick().await;
    assert!(i.source.is_file(), "not deleted under the new download");
    assert_eq!(e.grab_row(&i.id).cleanup, "removing");
    // Not in the engine yet, the new grab needs them out of its way (nothing may be there when
    // the engine adds it).
    e.state
        .store
        .blocking(|c| Ok(c.execute("UPDATE grabs SET state = 'unconfirmed', next_attempt_at = '2099-01-01T00:00:00Z', absent_since = NULL WHERE id = 'grb_ffffffffffffffffffffff01'", [])?))
        .unwrap();
    e.tick().await;
    assert_eq!(e.grab_row(&i.id).cleanup, "cleaned");
    assert!(!i.source.exists());
    assert_library_intact(&i).await;
}

/// The same with qBittorrent, which deletes the data itself when asked to.
#[tokio::test]
async fn with_qbittorrent_a_shared_torrent_is_kept_until_its_last_grab_goes() {
    let e = start_exec(ExecOptions::legacy()).await;
    let file = format!("{NAME}.mkv");
    let (hash, r) = e.publish(NAME, NAME, vec![(file.clone(), mkv(2))], 8.0, false);
    e.search_results("The Matrix 1999", vec![r]);
    let (s, v, text) = e
        .json(
            e.post("/api/v1/plans")
                .json(&json!({ "media_id": "movie:tmdb:603", "execute": true })),
        )
        .await;
    assert_eq!(s, 201, "{text}");
    let id = v["plan"]["execution"]["grabs"][0]
        .as_str()
        .unwrap()
        .to_string();
    e.tick().await;
    qb::complete(&e.qb, &hash);
    e.tick().await;
    assert_eq!(e.grab_row(&id).state, "imported");
    let source = e.downloads.join(&file);
    another_grab(&e, &id, NEW, DOWNLOADING);
    qb::set_state(&e.qb, &hash, "downloading", 0.5);
    for (grab, remove) in [
        (id.as_str(), "keep"),
        (id.as_str(), "torrent"),
        (id.as_str(), "torrent_and_data"),
    ] {
        cancel(&e, grab, remove).await;
        let q = e.qb.lock().unwrap();
        assert!(source.is_file() && q.torrents.contains_key(&hash));
        assert!(
            !q.log
                .iter()
                .any(|l| l.starts_with("delete") || l.starts_with("pause")),
            "{remove}: {:?}",
            q.log
        );
    }
    cancel(&e, NEW, "torrent_and_data").await;
    e.tick().await;
    assert!(!source.exists() && !e.qb.lock().unwrap().torrents.contains_key(&hash));
}

#[tokio::test]
async fn a_strangers_file_beside_the_download_survives_its_removal() {
    // The embedded engine writes files under their own names: nothing else is its work.
    let e = start_exec(ExecOptions::default()).await;
    let i = imported_movie(&e).await;
    let beside = e.downloads.join(format!("{NAME}/{NAME}.mkv.!qB"));
    std::fs::write(&beside, b"someone else's").unwrap();
    cancel(&e, &i.id, "torrent_and_data").await;
    e.tick().await;
    assert_eq!(e.grab_row(&i.id).cleanup, "cleaned");
    assert!(!i.source.exists());
    assert_eq!(std::fs::read(&beside).unwrap(), b"someone else's");
}

/// qBittorrent can name an incomplete file `<name>.!qB`, and deletes its own files itself: one
/// that is still there afterwards is someone else's.
#[tokio::test]
async fn with_qbittorrent_a_file_with_the_incomplete_suffix_is_left_alone() {
    for complete in [true, false] {
        let e = start_exec(ExecOptions::legacy()).await;
        let file = format!("{NAME}.mkv");
        let (hash, r) = e.publish(NAME, NAME, vec![(file.clone(), mkv(2))], 8.0, false);
        e.search_results("The Matrix 1999", vec![r]);
        let (s, v, text) = e
            .json(
                e.post("/api/v1/plans")
                    .json(&json!({ "media_id": "movie:tmdb:603", "execute": true })),
            )
            .await;
        assert_eq!(s, 201, "{text}");
        let id = v["plan"]["execution"]["grabs"][0]
            .as_str()
            .unwrap()
            .to_string();
        e.tick().await;
        if complete {
            qb::complete(&e.qb, &hash);
        } else {
            qb::set_state(&e.qb, &hash, "downloading", 0.5);
        }
        let suffixed = e.downloads.join(format!("{file}.!qB"));
        std::fs::write(&suffixed, b"data").unwrap();
        cancel(&e, &id, "torrent_and_data").await;
        e.tick().await;
        assert_eq!(e.grab_row(&id).cleanup, "cleaned");
        assert!(!e.downloads.join(&file).exists());
        assert!(suffixed.exists(), "complete: {complete}");
    }
}

#[tokio::test]
async fn a_removal_journaled_by_an_older_version_leaves_a_strangers_file_alone() {
    let e = start_exec(ExecOptions::default()).await;
    let i = imported_movie(&e).await;
    let beside = e.downloads.join(format!("{NAME}/{NAME}.mkv.!qB"));
    std::fs::write(&beside, b"someone else's").unwrap();
    let entry = |p: &PathBuf| json!({ "path": p, "size": std::fs::metadata(p).unwrap().len(), "ino": ino(p) });
    let files = json!([entry(&i.source), entry(&beside)]).to_string();
    e.state
        .store
        .blocking(move |c| Ok(c.execute("UPDATE grabs SET cleanup = 'removing', cleanup_files = ?1, cleanup_at = '2026-01-01T00:00:00Z'", [files])?))
        .unwrap();
    e.fake.lock().unwrap().torrents.remove(&i.hash);
    e.tick().await;
    assert_eq!(e.grab_row(&i.id).cleanup, "cleaned");
    assert!(!i.source.exists());
    assert_eq!(std::fs::read(&beside).unwrap(), b"someone else's");
}

#[tokio::test]
async fn a_cancelled_grabs_missing_library_copy_still_keeps_the_download() {
    let e = start_exec(ExecOptions::default()).await;
    let i = imported_movie(&e).await;
    another_grab(&e, &i.id, NEW, DOWNLOADING);
    std::fs::remove_file(&i.dest).unwrap();
    cancel(&e, &i.id, "torrent_and_data").await;
    assert_eq!(e.grab_row(&i.id).cleanup, "none");
    let (s, v, _) = e
        .json(
            e.post(&format!("/api/v1/queue/{NEW}/cancel"))
                .json(&json!({ "remove": "torrent_and_data", "ignore_seed_criteria": true })),
        )
        .await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (409, Some("cleanup_blocked")),
        "{v}"
    );
    let why = v["error"]["message"].as_str().unwrap();
    assert!(why.contains("is missing"), "{why}");
    assert_untouched(&e, &i);
}

#[tokio::test]
async fn a_download_kept_while_the_clean_up_waited_for_it_is_not_removed() {
    use arr::downloads::{CancelOptions, Removal, cancel_locked};
    let e = start_exec(ExecOptions::default()).await;
    let i = imported_movie(&e).await;
    e.seeded(&i.hash, 2.5, 9000, true);
    let worker = &e.state.worker;
    let guard = worker.grabs.lock().await;
    worker.set_cleanup_cursor("");
    let st = e.state.clone();
    let pass = tokio::spawn(async move {
        arr::downloads::cleanup(&st, time::OffsetDateTime::now_utc())
            .await
            .unwrap()
    });
    // (the pass has picked the download, and can get no further than the lock)
    while worker.cleanup_cursor() != i.id {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let keep = CancelOptions {
        blocklist: false,
        removal: Removal::Keep,
        ignore_seed_criteria: false,
        research: false,
        only_unfinished: false,
    };
    assert!(cancel_locked(&e.state, &i.id, keep).await.is_ok());
    drop(guard);
    pass.await.unwrap();
    assert_eq!(e.grab_row(&i.id).cleanup, "kept");
    assert_untouched(&e, &i);
}

#[tokio::test]
async fn a_finished_grab_whose_import_failed_still_owes_its_seeding() {
    const FAILED: &str = "state = 'failed', cleanup = 'seeding', seed_ratio = 3.0, imported_at = NULL, imported_files = 0";
    const KEPT: &str =
        "state = 'failed', cleanup = 'disabled', imported_at = NULL, imported_files = 0";
    let e = start_exec(ExecOptions::default()).await;
    let i = imported_movie(&e).await;
    another_grab(&e, &i.id, OTHER, FAILED);
    e.seeded(&i.hash, 2.5, 9000, true);
    for _ in 0..2 {
        e.tick().await;
    }
    assert_untouched(&e, &i);
    cancel(&e, &i.id, "torrent_and_data").await;
    assert_untouched(&e, &i);
    e.seeded(&i.hash, 3.5, 9000, true);
    for _ in 0..2 {
        e.tick().await;
    }
    assert!(!i.source.exists());
    // Kept because failed downloads are not removed, it stays.
    let e = start_exec(ExecOptions::default()).await;
    let i = imported_movie(&e).await;
    another_grab(&e, &i.id, OTHER, KEPT);
    e.seeded(&i.hash, 3.5, 9000, true);
    for _ in 0..2 {
        e.tick().await;
    }
    assert_untouched(&e, &i);
    for other in [FAILED, KEPT] {
        // So does one whose torrent has more files to fetch since.
        let e = start_exec(ExecOptions::default()).await;
        let i = imported_movie(&e).await;
        another_grab(&e, &i.id, OTHER, other);
        e.set_state(&i.hash, "pausedDL", 0.5);
        cancel(&e, &i.id, "torrent_and_data").await;
        assert!(e.fake.lock().unwrap().torrents.contains_key(&i.hash));
        assert!(i.source.is_file());
        // One that failed incomplete owes nothing.
        let e = start_exec(ExecOptions::default()).await;
        let i = imported_movie(&e).await;
        let incomplete = format!("{other}, progress = 0.5, completed_at = NULL");
        another_grab(&e, &i.id, OTHER, &incomplete);
        e.set_state(&i.hash, "pausedDL", 0.5);
        cancel(&e, &i.id, "torrent_and_data").await;
        for _ in 0..2 {
            e.tick().await;
        }
        assert!(!e.fake.lock().unwrap().torrents.contains_key(&i.hash));
        assert!(!i.source.exists());
    }
}

#[tokio::test]
async fn a_shared_download_cancelled_but_kept_keeps_the_torrent() {
    let e = start_exec(ExecOptions::default()).await;
    let i = imported_movie(&e).await;
    another_grab(&e, &i.id, NEW, DOWNLOADING);
    cancel(&e, NEW, "keep").await;
    assert_eq!(e.grab_row(NEW).cleanup, "kept");
    e.seeded(&i.hash, 3.5, 9000, true);
    for _ in 0..2 {
        e.tick().await;
    }
    assert_untouched(&e, &i);
    cancel(&e, &i.id, "torrent_and_data").await;
    assert_untouched(&e, &i);

    // Also when the same torrent is grabbed again beside the two.
    let e = start_exec(ExecOptions::default()).await;
    let i = imported_movie(&e).await;
    another_grab(&e, &i.id, NEW, DOWNLOADING);
    cancel(&e, NEW, "keep").await;
    let third = grab_again(&e, &i.id).await;
    e.tick().await;
    cancel(&e, &i.id, "torrent_and_data").await;
    cancel(&e, &third, "torrent_and_data").await;
    for _ in 0..2 {
        e.tick().await;
    }
    assert_eq!(e.grab_row(NEW).cleanup, "kept");
    assert_untouched(&e, &i);
}

#[tokio::test]
async fn a_download_cancelled_and_grabbed_again_is_cleaned_up_like_any_other() {
    let e = start_exec(ExecOptions::default()).await;
    let (hash, r) = e.publish(
        NAME,
        NAME,
        vec![
            (format!("{NAME}.mkv"), mkv(2)),
            ("Sample/sample.mkv".to_string(), mkv(1)),
        ],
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
    let first = v["plan"]["execution"]["grabs"][0]
        .as_str()
        .unwrap()
        .to_string();
    e.tick().await;
    cancel(&e, &first, "keep").await;
    assert_eq!(e.grab_row(&first).cleanup, "kept");
    let again = grab_again(&e, &first).await;
    e.tick().await;
    e.complete(&hash);
    e.tick().await;
    assert_eq!(e.grab_row(&again).state, "imported");
    let source = e.downloads.join(format!("{NAME}/{NAME}.mkv"));
    assert!(source.is_file());
    e.seeded(&hash, 3.5, 9000, true);
    for _ in 0..2 {
        e.tick().await;
    }
    assert!(!source.exists());
    assert_eq!(e.grab_row(&again).cleanup, "cleaned");
}

#[tokio::test]
async fn cancelling_a_shared_download_asks_about_its_unmet_seed_goal_too() {
    let e = start_exec(ExecOptions::default()).await;
    let i = imported_movie(&e).await;
    another_grab(&e, &i.id, NEW, DOWNLOADING);
    let (s, v, _) = e
        .json(
            e.post(&format!("/api/v1/queue/{}/cancel", i.id))
                .json(&json!({ "remove": "torrent_and_data" })),
        )
        .await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (409, Some("seed_criteria_unmet")),
        "{v}"
    );
    assert_eq!(e.grab_row(&i.id).cleanup, "seeding");
    cancel(&e, &i.id, "torrent_and_data").await;
    assert_eq!(e.grab_row(&i.id).cleanup, "none");
    assert_untouched(&e, &i);
}
