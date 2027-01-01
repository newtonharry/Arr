//! Completed-download import against real generated media: ffprobe validation, path safety,
//! no-overwrite, free space, copy fallback, sample durations, exact multi-episode ownership,
//! native revision replacement, and journal crash recovery.
#![recursion_limit = "256"]

mod common;

use common::*;
use serde_json::json;
use std::path::Path;

const OLD: &str = "Parity.Show.S01E01.1080p.WEB-DL.x264-OLD.mkv";

/// A managed library with "Parity Show" (tvdb 999002): three aired episodes, E01 owned by a
/// file on disk (WEBDL-1080p, revision 1) when `owned`.
async fn parity(o: ExecOptions, owned: bool) -> Exec {
    let e = start_exec(o).await;
    if owned {
        place_old_file(&e);
    }
    e.add("series:tvdb:999002").await;
    e
}

fn place_old_file(e: &Exec) -> std::path::PathBuf {
    let p = e.tv.join("Parity Show/Season 1").join(OLD);
    if !p.exists() {
        put(&e.tv, &format!("Parity Show/Season 1/{OLD}"), &mkv(1));
    }
    p
}

/// The native "propers and repacks: prefer and upgrade" setting, as a managed policy.
fn revisions() -> ExecOptions {
    ExecOptions {
        tv_extra: "revision_upgrades = true\n".into(),
        ..Default::default()
    }
}

async fn grab_episode(
    e: &Exec,
    ep: u16,
    title: &str,
    files: Vec<(String, Vec<u8>)>,
) -> (String, String) {
    let (hash, r) = e.publish(title, title, files, 1.5, false);
    e.search_results(&format!("Parity Show S01E{ep:02}"), vec![r]);
    let (s, v, text) = e.json(e.post("/api/v1/plans").json(&json!({ "media_id": format!("episode:tvdb:999002:1:{ep}"), "execute": true, "replan": true }))).await;
    assert_eq!(s, 201, "{text}");
    let id = v["plan"]["execution"]["grabs"][0]
        .as_str()
        .unwrap_or_else(|| panic!("not executed: {text}"))
        .to_string();
    e.tick().await;
    (id, hash)
}

fn episode_owned(e: &Exec, n: u16) -> bool {
    let index = e.state.index();
    let s = index.series(arr::ids::SeriesKey::Tvdb(999002)).unwrap();
    s.episodes
        .iter()
        .flatten()
        .find(|x| x.season == 1 && x.number == n)
        .unwrap()
        .has_file
}

#[tokio::test]
async fn unplayable_media_fails_is_blocklisted_and_never_owned() {
    let e = parity(
        ExecOptions {
            tv_extra: "redownload_failed = false\n".into(),
            ..Default::default()
        },
        true,
    )
    .await;
    let full = mkv(3);
    let cases: Vec<(u16, &str, Vec<u8>)> = vec![
        (
            2,
            "Parity.Show.S01E02.1080p.WEB-DL.x264-TRUNC",
            full[..full.len() / 2].to_vec(),
        ),
        (
            3,
            "Parity.Show.S01E03.1080p.WEB-DL.x264-AUDIO",
            audio_only(),
        ),
    ];
    for (ep, title, bytes) in cases {
        let (id, hash) = grab_episode(&e, ep, title, vec![(format!("{title}.mkv"), bytes)]).await;
        e.complete(&hash);
        e.tick().await;
        let g = e.grab_row(&id);
        assert_eq!(
            (g.state.as_str(), g.failure.as_deref()),
            ("failed", Some("invalid_media")),
            "{title}: {:?}",
            g.last_error
        );
        assert!(
            g.last_error
                .as_deref()
                .unwrap()
                .contains("no playable video")
        );
        assert!(!episode_owned(&e, ep), "{title} must not be owned");
        assert!(
            !e.tv
                .join(format!("Parity Show/Season 1/{title}.mkv"))
                .exists()
        );
        let (_, v, text) = e
            .json(e.get("/api/v1/blocklist?media_id=series:tvdb:999002"))
            .await;
        assert!(!text.contains(&hash), "blocklist carries no raw hash");
        assert!(
            v["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|b| b["grab_id"] == id.as_str())
        );
        // Removal of failed downloads applies (complete torrent: only once its share limit is met).
        assert_eq!(g.cleanup, "seeding");
        // autoRedownloadFailed is off in the fixture (Sonarr default omitted): no re-search queued.
        assert_eq!(g.retry.as_deref(), Some("none"));
    }
    // Junk with a video extension.
    let (id, hash) = grab_episode(
        &e,
        2,
        "Parity.Show.S01E02.1080p.WEB-DL.x264-JUNK",
        vec![(
            "Parity.Show.S01E02.1080p.WEB-DL.x264-JUNK.mkv".into(),
            vec![0x1a, 0x45, 0xdf, 0xa3, 1, 2, 3, 4],
        )],
    )
    .await;
    e.complete(&hash);
    e.tick().await;
    assert_eq!(e.grab_row(&id).failure.as_deref(), Some("invalid_media"));
}

#[cfg(unix)] // Unix permissions or symlinks
#[tokio::test]
async fn symlinks_existing_destinations_and_free_space_block_without_writing() {
    let e = parity(ExecOptions::default(), true).await;
    // 1. The completed source was replaced by a symlink pointing elsewhere.
    let title = "Parity.Show.S01E02.1080p.WEB-DL.x264-LINK";
    let (id, hash) = grab_episode(&e, 2, title, vec![(format!("{title}.mkv"), mkv(2))]).await;
    e.complete(&hash);
    let src = e.downloads.join(format!("{title}.mkv"));
    let elsewhere = e.downloads.parent().unwrap().join("outside.mkv");
    std::fs::write(&elsewhere, mkv(2)).unwrap();
    std::fs::remove_file(&src).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &src).unwrap();
    e.tick().await;
    let g = e.grab_row(&id);
    assert_eq!(g.state, "import_blocked");
    assert!(
        g.last_error.as_deref().unwrap().contains("symbolic link")
            || g.last_error
                .as_deref()
                .unwrap()
                .contains("not a regular file"),
        "{:?}",
        g.last_error
    );
    assert!(
        !e.tv
            .join(format!("Parity Show/Season 1/{title}.mkv"))
            .exists()
    );
    let (_, v, _) = e.json(e.get(&format!("/api/v1/queue/{id}"))).await;
    assert_eq!(v["grab"]["status"], "import_blocked");

    // 2. A file with the destination name already exists: never overwritten.
    let title = "Parity.Show.S01E03.1080p.WEB-DL.x264-DUP";
    let existing = e.tv.join(format!("Parity Show/Season 1/{title}.mkv"));
    std::fs::create_dir_all(existing.parent().unwrap()).unwrap();
    std::fs::write(&existing, b"user's own file").unwrap();
    let (id, hash) = grab_episode(&e, 3, title, vec![(format!("{title}.mkv"), mkv(2))]).await;
    e.complete(&hash);
    e.tick().await;
    let g = e.grab_row(&id);
    assert_eq!(g.state, "import_blocked");
    // The destination is reconciled before importing: the user's file is recognised as the
    // episode (or, if it appeared later, still never overwritten).
    let why = g.last_error.as_deref().unwrap();
    assert!(
        why.contains("already owned") || why.contains("nothing is overwritten"),
        "{why}"
    );
    assert_eq!(std::fs::read(&existing).unwrap(), b"user's own file");
    // Retry after the user moved their file away: imported.
    std::fs::remove_file(&existing).unwrap();
    let (s, v, _) = e.json(e.post(&format!("/api/v1/queue/{id}/retry"))).await;
    assert_eq!((s, v["action"].as_str()), (200, Some("reimport")));
    e.tick().await;
    assert_eq!(e.grab_row(&id).state, "imported");
    assert!(existing.is_file() && episode_owned(&e, 3));

    // 3. Minimum free space far above what the disk has: blocked, nothing written.
    let e = parity(
        ExecOptions {
            tv_extra: "minimum_free_space_mb = 10000000\n".into(),
            ..Default::default()
        },
        true,
    )
    .await;
    let title = "Parity.Show.S01E02.1080p.WEB-DL.x264-SPACE";
    let (id, hash) = grab_episode(&e, 2, title, vec![(format!("{title}.mkv"), mkv(2))]).await;
    e.complete(&hash);
    e.tick().await;
    let g = e.grab_row(&id);
    assert_eq!(g.state, "import_blocked");
    assert!(
        g.last_error
            .as_deref()
            .unwrap()
            .contains("not enough free space"),
        "{:?}",
        g.last_error
    );
    let leftovers: Vec<_> = walk(&e.tv);
    assert!(
        leftovers
            .iter()
            .all(|p| !p.contains(title) && !p.contains(".um-")),
        "{leftovers:?}"
    );
}

fn walk(dir: &Path) -> Vec<String> {
    let mut out = vec![];
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(&p));
            } else {
                out.push(p.display().to_string());
            }
        }
    }
    out
}

#[tokio::test]
async fn copy_fallback_and_native_sample_durations() {
    let e = parity(
        ExecOptions {
            tv_extra: "copy_using_hardlinks = false\n".into(),
            sample_detection: true,
            ..Default::default()
        },
        true,
    )
    .await;
    // A 3-second file for a 50-minute runtime is a sample (native minimum 600 s).
    let title = "Parity.Show.S01E02.1080p.WEB-DL.x264-SHORT";
    let (id, hash) = grab_episode(&e, 2, title, vec![(format!("{title}.mkv"), mkv(3))]).await;
    e.complete(&hash);
    e.tick().await;
    let g = e.grab_row(&id);
    assert_eq!(g.failure.as_deref(), Some("invalid_media"));
    let err = g.last_error.unwrap();
    assert!(
        err.contains("sample") && err.contains("600 s") && err.contains("sample_detection"),
        "{err}"
    );

    let e = parity(
        ExecOptions {
            tv_extra: "copy_using_hardlinks = false\n".into(),
            ..Default::default()
        },
        true,
    )
    .await;
    let title = "Parity.Show.S01E02.1080p.WEB-DL.x264-COPY";
    let (id, hash) = grab_episode(&e, 2, title, vec![(format!("{title}.mkv"), mkv(2))]).await;
    e.complete(&hash);
    e.tick().await;
    assert_eq!(e.grab_row(&id).state, "imported");
    let dest = e.tv.join(format!("Parity Show/Season 1/{title}.mkv"));
    let src = e.downloads.join(format!("{title}.mkv"));
    assert_ne!(ino(&dest), ino(&src), "copied, not linked");
    assert_eq!(std::fs::read(&dest).unwrap(), std::fs::read(&src).unwrap());
    assert!(playable(&dest).await);
    let (_, v, _) = e.json(e.get(&format!("/api/v1/queue/{id}"))).await;
    assert_eq!(v["imports"][0]["method"], "copy");
}

#[tokio::test]
async fn season_pack_maps_exact_multi_episode_ownership() {
    // Nothing owned yet in this variant.
    let e = parity(ExecOptions::default(), false).await;
    let name = "Parity.Show.S01.1080p.WEB-DL.x264-UM";
    let files = vec![
        (
            "Parity.Show.S01E01.1080p.WEB-DL.x264-UM.mkv".to_string(),
            mkv(2),
        ),
        (
            "Parity.Show.S01E02E03.1080p.WEB-DL.x264-UM.mkv".to_string(),
            mkv(3),
        ),
        ("Extras/Behind.The.Scenes.mkv".to_string(), mkv(1)),
    ];
    let (hash, r) = e.publish(name, name, files, 4.0, false);
    e.search_results("Parity Show S01", vec![r]);
    let (s, v, text) = e
        .json(
            e.post("/api/v1/plans")
                .json(&json!({ "media_id": "season:tvdb:999002:1", "execute": true })),
        )
        .await;
    assert_eq!(s, 201, "{text}");
    assert_eq!(v["plan"]["selection"], "season_pack", "{text}");
    let id = v["plan"]["execution"]["grabs"][0]
        .as_str()
        .unwrap()
        .to_string();
    let g = e.grab_row(&id);
    assert_eq!(g.targets.len(), 3);
    e.tick().await;
    e.complete(&hash);
    e.tick().await;
    let g = e.grab_row(&id);
    assert_eq!(g.state, "imported", "{:?}", g.last_error);
    assert_eq!(g.imported_files, 2);
    for n in 1..=3 {
        assert!(episode_owned(&e, n), "E{n:02}");
    }
    let season = e.tv.join("Parity Show/Season 1");
    assert!(
        season
            .join("Parity.Show.S01E01.1080p.WEB-DL.x264-UM.mkv")
            .is_file(),
        "season packs keep file names"
    );
    assert!(
        season
            .join("Parity.Show.S01E02E03.1080p.WEB-DL.x264-UM.mkv")
            .is_file()
    );
    assert!(!season.join("Behind.The.Scenes.mkv").exists());
    // One file owns both E02 and E03.
    let rows: Vec<(String, String)> = e
        .state
        .store
        .blocking(|c| {
            let mut stmt = c.prepare("SELECT f.path, t.target FROM files f JOIN file_targets t ON t.file_id = f.id WHERE f.present = 1 AND f.source = 'import' ORDER BY t.target")?;
            Ok(stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[1].0, rows[2].0);
    assert!(rows[1].0.ends_with("S01E02E03.1080p.WEB-DL.x264-UM.mkv"));
}

#[tokio::test]
async fn native_revision_upgrade_replaces_only_the_managed_file() {
    let e = parity(revisions(), true).await;
    let old = place_old_file(&e);
    let old_bytes = std::fs::read(&old).unwrap();
    // Ordinary search of an owned episode: nothing (owned, upgrades off).
    let proper = "Parity.Show.S01E01.PROPER.1080p.WEB-DL.x264-UM";
    let (hash, r) = e.publish(
        proper,
        proper,
        vec![(format!("{proper}.mkv"), mkv(3))],
        1.5,
        false,
    );
    let same = e
        .publish(
            "Parity.Show.S01E01.1080p.WEB-DL.x264-SAME",
            "same",
            vec![(
                "Parity.Show.S01E01.1080p.WEB-DL.x264-SAME.mkv".into(),
                mkv(2),
            )],
            1.5,
            false,
        )
        .1;
    let upgrade = e
        .publish(
            "Parity.Show.S01E01.PROPER.1080p.BluRay.x264-UP",
            "up",
            vec![(
                "Parity.Show.S01E01.PROPER.1080p.BluRay.x264-UP.mkv".into(),
                mkv(2),
            )],
            3.0,
            false,
        )
        .1;
    e.search_results("Parity Show S01E01", vec![r, same, upgrade]);
    let (_, v, _) = e
        .json(
            e.post("/api/v1/plans")
                .json(&json!({ "media_id": "episode:tvdb:999002:1:1" })),
        )
        .await;
    assert_eq!(v["plan"]["state"], "already_satisfied");
    // Explicit revision search: only the exact-quality PROPER is planned.
    let (s, v, text) = e.json(e.post("/api/v1/plans").json(&json!({ "media_id": "episode:tvdb:999002:1:1", "revisions": true, "replan": true, "execute": true }))).await;
    assert_eq!(s, 201, "{text}");
    assert_eq!(v["plan"]["units"][0]["status"], "planned", "{text}");
    assert!(
        v["plan"]["units"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("revision upgrade")
    );
    assert_eq!(v["plan"]["candidates"].as_array().unwrap().len(), 1);
    assert!(
        v["plan"]["candidates"][0]["title"]
            .as_str()
            .unwrap()
            .contains("PROPER.1080p.WEB-DL")
    );
    let id = v["plan"]["execution"]["grabs"][0]
        .as_str()
        .unwrap()
        .to_string();
    assert!(e.grab_row(&id).targets[0].replaces);
    e.tick().await;
    e.complete(&hash);
    e.tick().await;
    let g = e.grab_row(&id);
    assert_eq!(g.state, "imported", "{:?}", g.last_error);
    let new = e.tv.join(format!("Parity Show/Season 1/{proper}.mkv"));
    assert!(
        new.is_file() && !old.exists(),
        "the managed file was replaced"
    );
    assert!(
        walk(&e.tv).iter().all(|p| !p.contains(".um-")),
        "no backup or staging leftovers"
    );
    let index = e.state.index();
    let ep = index
        .series(arr::ids::SeriesKey::Tvdb(999002))
        .unwrap()
        .episodes
        .as_ref()
        .unwrap()[0]
        .clone();
    let ev = ep.file.unwrap();
    assert_eq!(
        ev.revision,
        Some(arr::release::Revision {
            version: 2,
            real: 0
        })
    );
    assert_eq!(ev.source, "import");
    let (_, v, _) = e.json(e.get("/api/v1/history?kind=file_replaced")).await;
    assert_eq!(v["items"].as_array().unwrap().len(), 1);
    let _ = old_bytes;
}

#[tokio::test]
async fn unknown_revision_fails_closed_and_import_time_recheck_protects_the_original() {
    // Unknown revision in the native evidence: no revision upgrade is planned.
    let e = parity(revisions(), true).await;
    place_old_file(&e);
    e.state
        .store
        .blocking(|c| {
            Ok(c.execute(
                "UPDATE files SET revision_version = NULL, revision_real = NULL WHERE path LIKE 'Parity Show/%'",
                [],
            )?)
        })
        .unwrap();
    e.state.reload_index().await.unwrap();
    let proper = "Parity.Show.S01E01.PROPER.1080p.WEB-DL.x264-UM";
    let (_, r) = e.publish(
        proper,
        proper,
        vec![(format!("{proper}.mkv"), mkv(3))],
        1.5,
        false,
    );
    e.search_results("Parity Show S01E01", vec![r]);
    let (_, v, text) = e
        .json(
            e.post("/api/v1/plans")
                .json(&json!({ "media_id": "episode:tvdb:999002:1:1", "revisions": true })),
        )
        .await;
    assert_eq!(v["plan"]["state"], "already_satisfied", "{text}");
    assert!(
        v["plan"]["units"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("covers_owned"),
        "{text}"
    );

    // Known revision at plan time, but the evidence changes before import (equal now): refused.
    let e = parity(revisions(), true).await;
    let old = place_old_file(&e);
    let (hash, r) = e.publish(
        proper,
        proper,
        vec![(format!("{proper}.mkv"), mkv(3))],
        1.5,
        false,
    );
    e.search_results("Parity Show S01E01", vec![r]);
    let (_, v, _) = e
        .json(e.post("/api/v1/plans").json(
            &json!({ "media_id": "episode:tvdb:999002:1:1", "revisions": true, "execute": true }),
        ))
        .await;
    let id = v["plan"]["execution"]["grabs"][0]
        .as_str()
        .unwrap()
        .to_string();
    e.tick().await;
    e.state
        .store
        .blocking(|c| {
            Ok(c.execute(
                "UPDATE files SET revision_version = 2 WHERE path LIKE 'Parity Show/%'",
                [],
            )?)
        })
        .unwrap();
    e.state.reload_index().await.unwrap();
    e.complete(&hash);
    e.tick().await;
    let g = e.grab_row(&id);
    assert_eq!(g.state, "import_blocked");
    assert!(
        g.last_error.as_deref().unwrap().contains("not higher"),
        "{:?}",
        g.last_error
    );
    assert!(old.is_file(), "original untouched");
}

#[tokio::test]
async fn crash_recovery_restores_originals_and_rolls_back_uncommitted_imports() {
    let mut e = parity(ExecOptions::default(), true).await;
    let old = place_old_file(&e);
    let original = std::fs::read(&old).unwrap();
    let season = old.parent().unwrap().to_path_buf();
    // A replacement interrupted after the original was moved aside and the new file published,
    // but before the database commit.
    let staged_new = season.join("Parity.Show.S01E01.PROPER.1080p.WEB-DL.x264-UM.mkv");
    std::fs::write(&staged_new, mkv(2)).unwrap();
    let backup = season.join(".um-backup-900.orig");
    std::fs::rename(&old, &backup).unwrap();
    // A plain import interrupted while staged (and already linked into place).
    let staged = season.join(".um-import-901.partial");
    std::fs::write(&staged, mkv(2)).unwrap();
    let linked = season.join("Parity.Show.S01E02.1080p.WEB-DL.x264-UM.mkv");
    std::fs::hard_link(&staged, &linked).unwrap();
    // A committed replacement whose backup was not removed yet.
    let leftover = season.join(".um-backup-902.orig");
    std::fs::write(&leftover, b"old").unwrap();
    let tv = e.tv.display().to_string();
    let (n, s, b, l) = (
        ino(&staged_new) as i64,
        ino(&staged) as i64,
        ino(&backup) as i64,
        ino(&leftover) as i64,
    );
    let (staged_s, backup_s, leftover_s) = (
        staged.display().to_string(),
        backup.display().to_string(),
        leftover.display().to_string(),
    );
    e.state
        .store
        .blocking(move |c| {
            c.execute("INSERT INTO grabs (id, media_id, target, release_ref, info_hash, title, category, save_path, remove_completed, remove_failed, origin, payload_kind, payload, state, active, next_attempt_at, created_at, updated_at)
                       VALUES ('grb_000000000000000000000001', 'series:tvdb:999002', 'episode:tvdb:999002:1:1', 'rel_x', ?1, 't', 'tv-sonarr', '/downloads', 1, 1, 'interactive', 'magnet', x'00', 'importing', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')", ["b".repeat(40)])?;
            let ins = "INSERT INTO import_journal (id, grab_id, source, root, dest, targets, size, method, state, staged, staged_ino, replaced_path, backup, backup_ino, updated_at) VALUES (?1, 'grb_000000000000000000000001', '/x', ?2, ?3, '[]', 1, 'hardlink', ?4, ?5, ?6, ?7, ?8, ?9, '2026-01-01T00:00:00Z')";
            c.execute(ins, rusqlite::params![900, tv, "Parity Show/Season 1/Parity.Show.S01E01.PROPER.1080p.WEB-DL.x264-UM.mkv", "published", Option::<String>::None, n, format!("Parity Show/Season 1/{OLD}"), backup_s, b])?;
            c.execute(ins, rusqlite::params![901, tv, "Parity Show/Season 1/Parity.Show.S01E02.1080p.WEB-DL.x264-UM.mkv", "staged", staged_s, s, Option::<String>::None, Option::<String>::None, Option::<i64>::None])?;
            c.execute(ins, rusqlite::params![902, tv, "Parity Show/Season 1/x.mkv", "committed", Option::<String>::None, Option::<i64>::None, Option::<String>::None, leftover_s, l])?;
            Ok(())
        })
        .unwrap();
    let recovery = e.restart().await;
    let notes: Vec<&str> = recovery["journal"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n.as_str().unwrap())
        .collect();
    assert!(
        notes
            .iter()
            .any(|n| n.contains("journal 900: restored the original")),
        "{recovery}"
    );
    assert!(
        notes.iter().any(|n| n.contains("journal 901: rolled back")),
        "{recovery}"
    );
    assert!(
        notes
            .iter()
            .any(|n| n.contains("journal 902: removed the leftover backup")),
        "{recovery}"
    );
    assert_eq!(
        std::fs::read(&old).unwrap(),
        original,
        "original restored byte for byte"
    );
    assert!(
        !staged_new.exists() && !backup.exists(),
        "uncommitted replacement removed"
    );
    assert!(
        !staged.exists() && !linked.exists(),
        "uncommitted import removed (our inode only)"
    );
    assert!(!leftover.exists(), "committed backup cleaned");
    assert_eq!(
        e.grab_row("grb_000000000000000000000001").state,
        "completed",
        "the import will be retried"
    );
    let states: Vec<String> = e
        .state
        .store
        .blocking(|c| {
            let mut stmt = c.prepare("SELECT state FROM import_journal ORDER BY id")?;
            Ok(stmt
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap();
    assert_eq!(states, ["rolled_back", "rolled_back", "backup_removed"]);
    // A second recovery is a no-op.
    let again = e.restart().await;
    assert!(again["journal"].as_array().unwrap().is_empty());
}

#[cfg(unix)] // Unix permissions or symlinks
#[tokio::test]
async fn unreadable_sources_block_instead_of_failing_the_release() {
    use std::os::unix::fs::PermissionsExt;
    let e = parity(ExecOptions::default(), true).await;
    let title = "Parity.Show.S01E02.1080p.WEB-DL.x264-PERM";
    let (id, hash) = grab_episode(&e, 2, title, vec![(format!("{title}.mkv"), mkv(2))]).await;
    e.complete(&hash);
    let src = e.downloads.join(format!("{title}.mkv"));
    std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::File::open(&src).is_ok() {
        eprintln!("running with privileges that ignore file modes; skipping");
        return;
    }
    e.tick().await;
    let g = e.grab_row(&id);
    assert_eq!(g.state, "import_blocked", "{:?}", g.last_error);
    assert!(g.last_error.as_deref().unwrap().contains("read access"));
    let (_, v, _) = e.json(e.get("/api/v1/blocklist")).await;
    assert!(v["items"].as_array().unwrap().is_empty(), "not blocklisted");
    // Once readable, a retry imports it.
    std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o644)).unwrap();
    e.json(e.post(&format!("/api/v1/queue/{id}/retry"))).await;
    e.tick().await;
    assert_eq!(e.grab_row(&id).state, "imported");
}

#[tokio::test]
async fn a_lower_resolution_proper_is_not_an_exact_quality_revision() {
    let e = parity(revisions(), true).await;
    let old = place_old_file(&e);
    let original = std::fs::read(&old).unwrap();
    // Advertised as the owned WEBDL-1080p with a higher revision; the file is 720p.
    let proper = "Parity.Show.S01E01.PROPER.1080p.WEB-DL.x264-LOW";
    let (hash, r) = e.publish(
        proper,
        proper,
        vec![(format!("{proper}.mkv"), mkv_sized(2, 1280, 720))],
        1.5,
        false,
    );
    e.search_results("Parity Show S01E01", vec![r]);
    let (_, v, text) = e
        .json(e.post("/api/v1/plans").json(
            &json!({ "media_id": "episode:tvdb:999002:1:1", "revisions": true, "execute": true }),
        ))
        .await;
    let id = v["plan"]["execution"]["grabs"][0]
        .as_str()
        .unwrap_or_else(|| panic!("{text}"))
        .to_string();
    e.tick().await;
    e.complete(&hash);
    e.tick().await;
    let g = e.grab_row(&id);
    assert_eq!(
        g.failure.as_deref(),
        Some("wrong_quality"),
        "{:?}",
        g.last_error
    );
    assert!(g.last_error.unwrap().contains("exact quality"));
    assert_eq!(
        std::fs::read(&old).unwrap(),
        original,
        "the owned file is untouched"
    );
    assert!(
        walk(&e.tv)
            .iter()
            .all(|p| !p.contains(".um-") && !p.contains("-LOW"))
    );
}

// ------------------------------------------------------------------- crash safety of the import

const MATRIX: &str = "The.Matrix.1999.1080p.WEB-DL.x264-UM";

/// A grab of The Matrix, sent to the client (not yet complete). Returns (grab id, hash).
async fn grab_movie(e: &Exec) -> (String, String) {
    let (hash, r) = e.publish(
        MATRIX,
        MATRIX,
        vec![(format!("{MATRIX}.mkv"), mkv(2))],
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
    let id = v["plan"]["execution"]["grabs"][0]
        .as_str()
        .unwrap()
        .to_string();
    e.tick().await;
    (id, hash)
}

/// Completes `hash` and stops the import of `grab` dead at `point`, then restarts.
async fn crash_at(e: &mut Exec, grab: &str, hash: &str, point: &'static str) -> serde_json::Value {
    e.complete(hash);
    arr::ingest::CRASH_AT
        .lock()
        .unwrap()
        .push((grab.to_string(), point));
    e.tick().await;
    arr::ingest::CRASH_AT
        .lock()
        .unwrap()
        .retain(|(g, _)| g != grab);
    assert_eq!(
        e.grab_row(grab).state,
        "importing",
        "{point}: left mid-import"
    );
    e.restart().await
}

fn library_files(root: &Path) -> Vec<String> {
    let mut v = walk(root);
    v.sort();
    v
}

#[tokio::test]
async fn a_movie_crash_after_the_commit_is_finished_not_blocked_by_its_own_file() {
    for point in ["after_commit", "before_apply"] {
        let mut e = start_exec(ExecOptions::default()).await;
        let (id, hash) = grab_movie(&e).await;
        crash_at(&mut e, &id, &hash, point).await;
        let folder = e.movies.join("The Matrix (1999)");
        let dest = folder.join(format!("{MATRIX}.mkv"));
        let before = library_files(&folder);
        assert_eq!(before, [dest.display().to_string()], "{point}");
        let bytes = std::fs::read(&dest).unwrap();
        assert_eq!(e.grab_row(&id).state, "completed", "{point}");
        e.tick().await;
        e.tick().await;
        let g = e.grab_row(&id);
        assert_eq!(g.state, "imported", "{point}: {:?}", g.last_error);
        assert_ne!(g.cleanup, "none", "{point}: clean-up never ran");
        assert_eq!(
            library_files(&folder),
            before,
            "{point}: nothing filed again"
        );
        assert_eq!(std::fs::read(&dest).unwrap(), bytes, "{point}");
    }
}

#[tokio::test]
async fn a_series_crash_after_the_commit_is_finished_not_blocked_by_its_own_file() {
    for point in ["after_commit", "before_apply"] {
        let mut e = parity(ExecOptions::default(), true).await;
        let title = "Parity.Show.S01E02.1080p.WEB-DL.x264-UM";
        let (id, hash) = grab_episode(&e, 2, title, vec![(format!("{title}.mkv"), mkv(2))]).await;
        crash_at(&mut e, &id, &hash, point).await;
        let folder = e.tv.join("Parity Show");
        let before = library_files(&folder);
        assert_eq!(before.len(), 2, "{point}: {before:?}");
        assert!(episode_owned(&e, 2), "{point}");
        e.tick().await;
        e.tick().await;
        let g = e.grab_row(&id);
        assert_eq!(g.state, "imported", "{point}: {:?}", g.last_error);
        assert_ne!(g.cleanup, "none", "{point}: clean-up never ran");
        assert_eq!(
            library_files(&folder),
            before,
            "{point}: nothing filed again"
        );
    }
}

#[tokio::test]
async fn a_crash_right_after_the_original_is_moved_aside_restores_it() {
    let mut e = parity(revisions(), true).await;
    let old = place_old_file(&e);
    let original = std::fs::read(&old).unwrap();
    let proper = "Parity.Show.S01E01.PROPER.1080p.WEB-DL.x264-UM";
    let (hash, r) = e.publish(
        proper,
        proper,
        vec![(format!("{proper}.mkv"), mkv(3))],
        1.5,
        false,
    );
    e.search_results("Parity Show S01E01", vec![r]);
    let (s, v, text) = e.json(e.post("/api/v1/plans").json(&json!({ "media_id": "episode:tvdb:999002:1:1", "revisions": true, "replan": true, "execute": true }))).await;
    assert_eq!(s, 201, "{text}");
    let id = v["plan"]["execution"]["grabs"][0]
        .as_str()
        .unwrap()
        .to_string();
    e.tick().await;
    let recovery = crash_at(&mut e, &id, &hash, "after_backup").await;
    assert!(
        recovery["journal"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n.as_str().unwrap().contains("restored the original")),
        "{recovery}"
    );
    assert_eq!(std::fs::read(&old).unwrap(), original, "original restored");
    assert!(
        walk(&e.tv).iter().all(|p| !p.contains(".um-")),
        "no backup or staging leftovers: {:?}",
        walk(&e.tv)
    );
    assert_eq!(e.grab_row(&id).state, "completed");
    // The next import replaces it properly.
    e.tick().await;
    let g = e.grab_row(&id);
    assert_eq!(g.state, "imported", "{:?}", g.last_error);
    assert!(!old.exists());
    assert!(
        e.tv.join(format!("Parity Show/Season 1/{proper}.mkv"))
            .is_file()
    );
}

#[tokio::test]
async fn a_staging_name_already_taken_is_never_removed() {
    let e = start_exec(ExecOptions::default()).await;
    let (id, hash) = grab_movie(&e).await;
    // Another state folder sharing the library staged its own files under journal ids this
    // database also uses.
    let folder = e.movies.join("The Matrix (1999)");
    std::fs::create_dir_all(&folder).unwrap();
    let theirs: Vec<_> = (1..=5)
        .map(|n| folder.join(format!(".um-import-{n}.partial")))
        .collect();
    for p in &theirs {
        std::fs::write(p, b"not ours").unwrap();
    }
    e.complete(&hash);
    e.tick().await;
    let g = e.grab_row(&id);
    assert_eq!(g.state, "imported", "{:?}", g.last_error);
    for p in &theirs {
        assert_eq!(std::fs::read(p).unwrap(), b"not ours", "{}", p.display());
    }
    assert!(folder.join(format!("{MATRIX}.mkv")).is_file());
}

#[tokio::test]
async fn one_journal_row_that_cannot_be_recovered_does_not_stop_the_others() {
    let mut e = parity(ExecOptions::default(), true).await;
    let season = e.tv.join("Parity Show/Season 1");
    // Row 900: an original moved aside whose folder has since gone: it cannot be put back.
    let backup = season.join(".um-backup-900.orig");
    std::fs::write(&backup, b"original").unwrap();
    // Row 901: a plain import interrupted while staged.
    let staged = season.join(".um-import-901.partial");
    std::fs::write(&staged, mkv(2)).unwrap();
    let tv = e.tv.display().to_string();
    let (b, s) = (ino(&backup) as i64, ino(&staged) as i64);
    let (backup_s, staged_s) = (backup.display().to_string(), staged.display().to_string());
    e.state
        .store
        .blocking(move |c| {
            c.execute("INSERT INTO grabs (id, media_id, target, release_ref, info_hash, title, category, save_path, remove_completed, remove_failed, origin, payload_kind, payload, state, active, next_attempt_at, created_at, updated_at)
                       VALUES ('grb_000000000000000000000001', 'series:tvdb:999002', 'episode:tvdb:999002:1:1', 'rel_x', ?1, 't', 'tv-sonarr', '/downloads', 1, 1, 'interactive', 'magnet', x'00', 'importing', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')", ["b".repeat(40)])?;
            let ins = "INSERT INTO import_journal (id, grab_id, source, root, dest, targets, size, method, state, staged, staged_ino, replaced_path, backup, backup_ino, updated_at) VALUES (?1, 'grb_000000000000000000000001', '/x', ?2, ?3, '[]', 1, 'hardlink', ?4, ?5, ?6, ?7, ?8, ?9, '2026-01-01T00:00:00Z')";
            c.execute(ins, rusqlite::params![900, tv, "Gone/x.mkv", "backed_up", Option::<String>::None, Option::<i64>::None, "Gone/x.mkv", backup_s, b])?;
            c.execute(ins, rusqlite::params![901, tv, "Parity Show/Season 1/y.mkv", "staged", staged_s, s, Option::<String>::None, Option::<String>::None, Option::<i64>::None])?;
            Ok(())
        })
        .unwrap();
    let recovery = e.restart().await;
    let notes = recovery["journal"].to_string();
    assert!(notes.contains("journal 900: recovery failed"), "{recovery}");
    assert!(notes.contains("journal 901: rolled back"), "{recovery}");
    assert!(!staged.exists(), "the other row was recovered");
    assert!(backup.exists(), "the backup is kept for the next start");
    assert_eq!(
        e.grab_row("grb_000000000000000000000001").state,
        "completed",
        "the interrupted import is retried"
    );
    let (state, error): (String, Option<String>) = e
        .state
        .store
        .blocking(|c| {
            Ok(c.query_row(
                "SELECT state, error FROM import_journal WHERE id = 900",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!(state, "backed_up", "left for the next start");
    assert!(error.unwrap().contains("recovery failed"));
}

#[tokio::test]
async fn an_import_whose_lease_ran_out_is_retried_without_a_restart() {
    let e = start_exec(ExecOptions::default()).await;
    let (id, hash) = grab_movie(&e).await;
    e.complete(&hash);
    // Left `importing` by an import that stopped part way (its lease long gone).
    let id2 = id.clone();
    e.state
        .store
        .blocking(move |c| {
            c.execute("UPDATE grabs SET state = 'importing', completed_at = '2026-01-01T00:00:00Z', lease_owner = 'w_gone', lease_until = '2026-01-01T00:00:00Z' WHERE id = ?1", [id2])?;
            Ok(())
        })
        .unwrap();
    e.tick().await;
    let g = e.grab_row(&id);
    assert_eq!(g.state, "imported", "{:?}", g.last_error);
}

#[cfg(unix)] // a shell-script ffprobe
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_is_not_held_up_by_a_running_import_and_wins() {
    use std::os::unix::fs::PermissionsExt;
    // An ffprobe that takes its time over media (not over `-version`).
    let tmp = tempfile::tempdir().unwrap();
    let real = std::process::Command::new("sh")
        .arg("-c")
        .arg("command -v ffprobe")
        .output()
        .unwrap();
    let real = String::from_utf8_lossy(&real.stdout).trim().to_string();
    let script = tmp.path().join("ffprobe");
    std::fs::write(
        &script,
        format!("#!/bin/sh\ncase \"$*\" in *-version*) ;; *) sleep 3;; esac\nexec {real} \"$@\"\n"),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let e = start_exec(ExecOptions {
        library_extra: format!("ffprobe = '{}'\n", script.display()),
        ..Default::default()
    })
    .await;
    let (id, hash) = grab_movie(&e).await;
    e.complete(&hash);
    let st = e.state.clone();
    let pass = tokio::spawn(async move {
        arr::worker::tick(&st, time::OffsetDateTime::now_utc())
            .await
            .unwrap()
    });
    let waited = std::time::Instant::now();
    while e.grab_row(&id).state != "importing" {
        assert!(waited.elapsed().as_secs() < 20, "the import never started");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let asked = std::time::Instant::now();
    let (s, v, text) = e.json(e.post(&format!("/api/v1/queue/{id}/cancel"))).await;
    let took = asked.elapsed();
    assert_eq!(s, 200, "{text}");
    assert!(
        took < std::time::Duration::from_millis(2000),
        "the cancel waited for the import: {took:?}"
    );
    let _ = v;
    assert_eq!(e.grab_row(&id).state, "cancelled");
    pass.await.unwrap();
    // The cancel won: nothing was filed and the grab stays cancelled.
    let g = e.grab_row(&id);
    assert_eq!(g.state, "cancelled", "{:?}", g.last_error);
    let folder = e.movies.join("The Matrix (1999)");
    assert!(
        walk(&folder).is_empty(),
        "nothing filed: {:?}",
        walk(&folder)
    );
}

#[tokio::test]
async fn a_database_error_after_the_original_is_moved_aside_is_undone_before_a_retry() {
    let mut e = parity(revisions(), true).await;
    let old = place_old_file(&e);
    let original = std::fs::read(&old).unwrap();
    let proper = "Parity.Show.S01E01.PROPER.1080p.WEB-DL.x264-UM";
    let (hash, r) = e.publish(
        proper,
        proper,
        vec![(format!("{proper}.mkv"), mkv(3))],
        1.5,
        false,
    );
    e.search_results("Parity Show S01E01", vec![r]);
    let (s, v, text) = e.json(e.post("/api/v1/plans").json(&json!({ "media_id": "episode:tvdb:999002:1:1", "revisions": true, "replan": true, "execute": true }))).await;
    assert_eq!(s, 201, "{text}");
    let id = v["plan"]["execution"]["grabs"][0]
        .as_str()
        .unwrap()
        .to_string();
    e.tick().await;
    // The database refuses the write that follows moving the original aside.
    e.state
        .store
        .blocking(|c| {
            c.execute_batch("CREATE TRIGGER refuse_backed_up BEFORE UPDATE OF state ON import_journal WHEN NEW.state = 'backed_up' BEGIN SELECT RAISE(ABORT, 'refused for a test'); END;")?;
            Ok(())
        })
        .unwrap();
    e.complete(&hash);
    e.tick().await;
    assert_eq!(e.grab_row(&id).state, "import_blocked");
    e.state
        .store
        .blocking(|c| {
            c.execute_batch("DROP TRIGGER refuse_backed_up;")?;
            Ok(())
        })
        .unwrap();
    // Retried without a restart: the first attempt is undone, then the replacement is made.
    let (s, _, text) = e.json(e.post(&format!("/api/v1/queue/{id}/retry"))).await;
    assert_eq!(s, 200, "{text}");
    e.tick().await;
    let g = e.grab_row(&id);
    assert_eq!(g.state, "imported", "{:?}", g.last_error);
    let new = e.tv.join(format!("Parity Show/Season 1/{proper}.mkv"));
    assert!(new.is_file() && !old.exists());
    // A restart finds nothing to undo: the replacement stays.
    let recovery = e.restart().await;
    assert!(
        recovery["journal"].as_array().unwrap().is_empty(),
        "{recovery}"
    );
    assert!(new.is_file() && !old.exists(), "the replacement was kept");
    assert!(
        walk(&e.tv).iter().all(|p| !p.contains(".um-")),
        "{:?}",
        walk(&e.tv)
    );
    let _ = original;
}

/// A grab whose replacement of the episode stops on a database error right after the original
/// is moved aside (the journal row stays unfinished). Returns the grab, the hash, the original
/// file, and the replacement's name.
async fn blocked_after_the_original_is_moved_aside(
    e: &Exec,
) -> (String, String, std::path::PathBuf, &'static str) {
    let old = place_old_file(e);
    let proper = "Parity.Show.S01E01.PROPER.1080p.WEB-DL.x264-UM";
    let (hash, r) = e.publish(
        proper,
        proper,
        vec![(format!("{proper}.mkv"), mkv(3))],
        1.5,
        false,
    );
    e.search_results("Parity Show S01E01", vec![r]);
    let (s, v, text) = e.json(e.post("/api/v1/plans").json(&json!({ "media_id": "episode:tvdb:999002:1:1", "revisions": true, "replan": true, "execute": true }))).await;
    assert_eq!(s, 201, "{text}");
    let id = v["plan"]["execution"]["grabs"][0]
        .as_str()
        .unwrap()
        .to_string();
    e.tick().await;
    e.state
        .store
        .blocking(|c| {
            c.execute_batch("CREATE TRIGGER refuse_backed_up BEFORE UPDATE OF state ON import_journal WHEN NEW.state = 'backed_up' BEGIN SELECT RAISE(ABORT, 'refused for a test'); END;")?;
            Ok(())
        })
        .unwrap();
    e.complete(&hash);
    e.tick().await;
    assert_eq!(e.grab_row(&id).state, "import_blocked");
    e.state
        .store
        .blocking(|c| {
            c.execute_batch("DROP TRIGGER refuse_backed_up;")?;
            Ok(())
        })
        .unwrap();
    (id, hash, old, proper)
}

#[cfg(unix)]
fn unfinished_rows(e: &Exec) -> i64 {
    e.state
        .store
        .blocking(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM import_journal WHERE state IN ('planned', 'staged', 'backed_up', 'published')",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap()
}

#[tokio::test]
async fn a_cancelled_attempt_is_undone_before_the_same_torrent_is_imported_again() {
    let mut e = parity(revisions(), true).await;
    let (id, hash, old, proper) = blocked_after_the_original_is_moved_aside(&e).await;
    // Cancelled (not blocklisted) and grabbed again.
    let (s, _, text) = e
        .json(
            e.post(&format!("/api/v1/queue/{id}/cancel"))
                .json(&json!({})),
        )
        .await;
    assert_eq!(s, 200, "{text}");
    let (s, v, text) = e.json(e.post("/api/v1/plans").json(&json!({ "media_id": "episode:tvdb:999002:1:1", "revisions": true, "replan": true, "execute": true }))).await;
    assert_eq!(s, 201, "{text}");
    let again = v["plan"]["execution"]["grabs"][0]
        .as_str()
        .unwrap_or_else(|| panic!("{text}"))
        .to_string();
    assert_ne!(again, id);
    e.tick().await;
    e.complete(&hash);
    e.tick().await;
    let g = e.grab_row(&again);
    assert_eq!(g.state, "imported", "{:?}", g.last_error);
    let new = e.tv.join(format!("Parity Show/Season 1/{proper}.mkv"));
    assert!(new.is_file() && !old.exists());
    // A restart finds nothing to undo: the new import stays.
    let recovery = e.restart().await;
    assert!(
        recovery["journal"].as_array().unwrap().is_empty(),
        "{recovery}"
    );
    assert!(new.is_file(), "the new import was kept");
}

#[cfg(unix)]
#[tokio::test]
async fn a_row_whose_files_cannot_be_looked_at_is_not_taken_as_rolled_back() {
    use std::os::unix::fs::PermissionsExt;
    let mut e = parity(revisions(), true).await;
    let (_id, _hash, old, _proper) = blocked_after_the_original_is_moved_aside(&e).await;
    assert_eq!(unfinished_rows(&e), 1);
    // The season folder can be listed but not looked inside.
    let season = old.parent().unwrap().to_path_buf();
    std::fs::set_permissions(&season, std::fs::Permissions::from_mode(0o600)).unwrap();
    if std::fs::symlink_metadata(season.join("x"))
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        // Still able to look inside (running as root): nothing to show here.
        std::fs::set_permissions(&season, std::fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }
    e.restart().await;
    assert_eq!(unfinished_rows(&e), 1, "the row is kept for a later start");
    // Once the folder can be read again, a start puts the original back.
    std::fs::set_permissions(&season, std::fs::Permissions::from_mode(0o755)).unwrap();
    e.restart().await;
    assert_eq!(unfinished_rows(&e), 0);
    assert!(old.is_file(), "the original is back");
}

#[cfg(unix)]
#[tokio::test]
async fn a_library_drive_that_is_not_mounted_at_startup_keeps_the_row() {
    let mut e = parity(revisions(), true).await;
    let (_id, _hash, old, _proper) = blocked_after_the_original_is_moved_aside(&e).await;
    let away = e.tv.with_extension("away");
    std::fs::rename(&e.tv, &away).unwrap();
    e.restart().await;
    assert_eq!(unfinished_rows(&e), 1, "no folder");
    std::fs::create_dir(&e.tv).unwrap();
    e.restart().await;
    assert_eq!(unfinished_rows(&e), 1, "an empty mount point");
    std::fs::remove_dir(&e.tv).unwrap();
    std::fs::rename(&away, &e.tv).unwrap();
    e.restart().await;
    assert_eq!(unfinished_rows(&e), 0);
    assert!(old.is_file(), "the original is back");
    no_leftovers(&e.tv);
}

#[cfg(unix)]
#[tokio::test]
async fn files_deleted_from_a_mounted_library_let_the_row_finish() {
    let mut e = parity(revisions(), true).await;
    blocked_after_the_original_is_moved_aside(&e).await;
    put(&e.tv, "Another Show/Season 1/x.mkv", b"x");
    std::fs::remove_dir_all(e.tv.join("Parity Show")).unwrap();
    e.restart().await;
    assert_eq!(unfinished_rows(&e), 0);
}

// ------------------------------------------------------------- blocked imports try again

fn hours(n: i64) -> time::OffsetDateTime {
    time::OffsetDateTime::now_utc() + time::Duration::hours(n)
}

/// How many times the history says this grab is blocked.
fn blocked_events(e: &Exec, id: &str) -> i64 {
    let id = id.to_string();
    e.state
        .store
        .blocking(move |c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM events WHERE kind = 'import_blocked' AND grab_id = ?1",
                [id],
                |r| r.get(0),
            )?)
        })
        .unwrap()
}

async fn blocklisted(e: &Exec) -> usize {
    let (_, v, _) = e.json(e.get("/api/v1/blocklist")).await;
    v["items"].as_array().unwrap().len()
}

/// An episode whose place in the library is taken by the user's own file: its import is
/// blocked. Returns the grab, the hash and that file.
async fn blocked_by_a_file(e: &Exec) -> (String, String, std::path::PathBuf) {
    let title = "Parity.Show.S01E03.1080p.WEB-DL.x264-DUP";
    let taken = e.tv.join(format!("Parity Show/Season 1/{title}.mkv"));
    std::fs::create_dir_all(taken.parent().unwrap()).unwrap();
    std::fs::write(&taken, b"user's own file").unwrap();
    let (id, hash) = grab_episode(e, 3, title, vec![(format!("{title}.mkv"), mkv(2))]).await;
    e.complete(&hash);
    e.tick().await;
    assert_eq!(e.grab_row(&id).state, "import_blocked");
    (id, hash, taken)
}

#[tokio::test]
async fn a_blocked_import_is_tried_again_by_itself_after_its_backoff() {
    let e = parity(ExecOptions::default(), true).await;
    let (id, _, taken) = blocked_by_a_file(&e).await;
    std::fs::remove_file(&taken).unwrap();
    e.tick().await;
    assert_eq!(e.grab_row(&id).state, "import_blocked", "not due yet");
    e.tick_at(hours(7)).await;
    let g = e.grab_row(&id);
    assert_eq!(g.state, "imported", "{:?}", g.last_error);
    assert!(taken.is_file() && episode_owned(&e, 3));
}

#[tokio::test]
async fn an_import_that_stays_blocked_is_reported_once() {
    let e = parity(
        ExecOptions {
            tv_extra: "minimum_free_space_mb = 10000000\n".into(),
            ..Default::default()
        },
        true,
    )
    .await;
    let title = "Parity.Show.S01E02.1080p.WEB-DL.x264-SPACE";
    let (id, hash) = grab_episode(&e, 2, title, vec![(format!("{title}.mkv"), mkv(2))]).await;
    e.complete(&hash);
    e.tick().await;
    let first = e.grab_row(&id);
    assert_eq!(first.state, "import_blocked");
    for n in 1..=3 {
        // The free space it names is never quite the same.
        let gid = id.clone();
        e.state
            .store
            .blocking(move |c| {
                Ok(c.execute(
                    "UPDATE grabs SET last_error = replace(last_error, '(', '(1') WHERE id = ?1",
                    [gid],
                )?)
            })
            .unwrap();
        e.tick_at(hours(7 * n)).await;
        let g = e.grab_row(&id);
        assert_eq!(g.state, "import_blocked", "{:?}", g.last_error);
        assert_eq!(g.attempts, first.attempts + n, "tried again");
        assert!(
            g.next_attempt_at > arr::downloads::ts(hours(7 * n)),
            "and waits"
        );
    }
    assert_eq!(blocked_events(&e, &id), 1);
    assert_eq!(blocklisted(&e).await, 0);
}

#[tokio::test]
async fn blocked_imports_never_hold_up_a_new_download() {
    let e = start_exec(ExecOptions::default()).await;
    let (id, hash) = grab_movie(&e).await;
    // More blocked imports than one pass takes, all long due.
    e.state
        .store
        .blocking(|c| {
            for n in 1..=6 {
                c.execute("INSERT INTO grabs (id, media_id, target, release_ref, info_hash, title, category, save_path, remove_completed, remove_failed, origin, payload_kind, payload, state, active, next_attempt_at, completed_at, created_at, updated_at)
                           VALUES (?1, 'series:tvdb:999002', 'episode:tvdb:999002:1:1', 'rel_x', ?2, 't', 'tv-sonarr', '/downloads', 1, 1, 'interactive', 'magnet', x'00', 'import_blocked', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    [format!("grb_{n:024}"), format!("{n:040}")])?;
            }
            Ok(())
        })
        .unwrap();
    e.complete(&hash);
    e.tick().await;
    let g = e.grab_row(&id);
    assert_eq!(g.state, "imported", "{:?}", g.last_error);
    let tried = |e: &Exec| {
        (1..=6)
            .filter(|n| e.grab_row(&format!("grb_{n:024}")).attempts > 0)
            .count()
    };
    assert_eq!(tried(&e), 4, "the rest of the pass went to blocked ones");
    e.tick().await;
    assert_eq!(tried(&e), 6, "and each gets its turn");
}

#[tokio::test]
async fn a_blocked_import_whose_torrent_is_in_trouble_is_not_failed_for_it() {
    let e = parity(ExecOptions::default(), true).await;
    let (id, hash, taken) = blocked_by_a_file(&e).await;
    // The drive the download is on went away: the client reports an error, for hours.
    e.set_state(&hash, "error", 1.0);
    for n in [7, 8, 9] {
        e.tick_at(hours(n)).await;
        let g = e.grab_row(&id);
        assert_eq!(g.state, "import_blocked", "{:?}", g.last_error);
    }
    assert_eq!(blocklisted(&e).await, 0);
    assert_eq!(blocked_events(&e, &id), 1);
    // It came back, and the user made room.
    e.complete(&hash);
    std::fs::remove_file(&taken).unwrap();
    e.tick_at(hours(16)).await;
    let g = e.grab_row(&id);
    assert_eq!(g.state, "imported", "{:?}", g.last_error);
}

#[tokio::test]
async fn a_blocked_import_tried_again_or_interrupted_is_not_failed_for_its_torrent() {
    for how in ["retry", "restart", "lease"] {
        let mut e = parity(ExecOptions::default(), true).await;
        let (id, hash, _) = blocked_by_a_file(&e).await;
        e.set_state(&hash, "error", 1.0);
        e.tick_at(hours(7)).await;
        if how == "retry" {
            let (s, v, text) = e.json(e.post(&format!("/api/v1/queue/{id}/retry"))).await;
            assert_eq!((s, v["action"].as_str()), (200, Some("reimport")), "{text}");
            let next = e.grab_row(&id).next_attempt_at;
            assert!(next <= arr::import::rfc3339(hours(7)), "due now: {next}");
        } else {
            // Stopped part way through an attempt.
            let gid = id.clone();
            e.state
                .store
                .blocking(move |c| {
                    Ok(c.execute("UPDATE grabs SET state = 'importing', lease_owner = 'w_gone', lease_until = '2026-01-01T00:00:00Z' WHERE id = ?1", [gid])?)
                })
                .unwrap();
            if how == "restart" {
                e.restart().await;
            }
        }
        let before = e.grab_row(&id).attempts;
        e.tick_at(hours(8)).await;
        assert_eq!(e.grab_row(&id).attempts, before + 1, "{how}: tried");
        e.tick_at(hours(9)).await;
        let g = e.grab_row(&id);
        assert_eq!(g.state, "import_blocked", "{how}: {:?}", g.last_error);
        assert_eq!(blocklisted(&e).await, 0, "{how}");
    }
}

// ------------------------------------------------------------- a library without hard links

/// Makes the library behave, for this grab, like a drive without hard links (exFAT, say).
fn no_hard_links(grab: &str) {
    arr::ingest::CRASH_AT
        .lock()
        .unwrap()
        .push((grab.to_string(), "no_hard_links"));
}

fn no_leftovers(root: &Path) {
    let files = walk(root);
    assert!(files.iter().all(|p| !p.contains(".um-")), "{files:?}");
}

#[tokio::test]
async fn a_library_without_hard_links_is_imported_into() {
    let mut e = start_exec(ExecOptions {
        movies_extra: "copy_using_hardlinks = false\n".into(),
        ..Default::default()
    })
    .await;
    let (id, hash) = grab_movie(&e).await;
    no_hard_links(&id);
    e.complete(&hash);
    e.tick().await;
    let g = e.grab_row(&id);
    assert_eq!(g.state, "imported", "{:?}", g.last_error);
    let dest = e.movies.join(format!("The Matrix (1999)/{MATRIX}.mkv"));
    let src = e.downloads.join(format!("{MATRIX}.mkv"));
    assert_eq!(std::fs::read(&dest).unwrap(), std::fs::read(&src).unwrap());
    no_leftovers(&e.movies);
    let recovery = e.restart().await;
    assert_eq!(recovery["journal"], json!([]), "{recovery}");
    assert!(dest.is_file());
}

/// A grab of a proper of the owned episode. Returns (grab, hash, its name).
async fn grab_proper(e: &Exec) -> (String, String, &'static str) {
    let proper = "Parity.Show.S01E01.PROPER.1080p.WEB-DL.x264-UM";
    let (hash, r) = e.publish(
        proper,
        proper,
        vec![(format!("{proper}.mkv"), mkv(3))],
        1.5,
        false,
    );
    e.search_results("Parity Show S01E01", vec![r]);
    let (s, v, text) = e.json(e.post("/api/v1/plans").json(&json!({ "media_id": "episode:tvdb:999002:1:1", "revisions": true, "replan": true, "execute": true }))).await;
    assert_eq!(s, 201, "{text}");
    let id = v["plan"]["execution"]["grabs"][0]
        .as_str()
        .unwrap()
        .to_string();
    e.tick().await;
    (id, hash, proper)
}

/// Such a drive also gives its files new numbers each time it is mounted, so nothing the
/// journal noted about them matches after a restart.
#[tokio::test]
async fn a_crash_at_any_point_is_undone_without_hard_links_or_stable_file_numbers() {
    for point in [
        "after_stage",
        "after_backup",
        "after_claim",
        "after_link",
        "after_published",
    ] {
        let mut e = parity(
            ExecOptions {
                tv_extra: "revision_upgrades = true\ncopy_using_hardlinks = false\n".into(),
                ..Default::default()
            },
            true,
        )
        .await;
        let old = place_old_file(&e);
        let original = std::fs::read(&old).unwrap();
        let (id, hash, proper) = grab_proper(&e).await;
        no_hard_links(&id);
        arr::ingest::CRASH_AT
            .lock()
            .unwrap()
            .push((id.clone(), point));
        e.complete(&hash);
        e.tick().await;
        arr::ingest::CRASH_AT
            .lock()
            .unwrap()
            .retain(|(g, p)| *g != id || *p != point);
        assert_eq!(e.grab_row(&id).state, "importing", "{point}");
        e.state
            .store
            .blocking(|c| {
                Ok(c.execute(
                    "UPDATE import_journal SET staged_ino = staged_ino + 1000000, backup_ino = backup_ino + 1000000",
                    [],
                )?)
            })
            .unwrap();
        let recovery = e.restart().await;
        assert_eq!(
            library_files(&e.tv.join("Parity Show")),
            [old.display().to_string()],
            "{point}: {recovery}"
        );
        assert_eq!(std::fs::read(&old).unwrap(), original, "{point}");
        e.tick().await;
        let g = e.grab_row(&id);
        assert_eq!(g.state, "imported", "{point}: {:?}", g.last_error);
        assert_eq!(
            library_files(&e.tv.join("Parity Show")),
            [e.tv
                .join(format!("Parity Show/Season 1/{proper}.mkv"))
                .display()
                .to_string()],
            "{point}"
        );
    }
}

#[tokio::test]
async fn a_committed_replacement_leaves_no_backup_when_file_numbers_change() {
    let mut e = parity(revisions(), true).await;
    let old = place_old_file(&e);
    let (id, hash, proper) = grab_proper(&e).await;
    arr::ingest::CRASH_AT
        .lock()
        .unwrap()
        .push((id.clone(), "after_commit"));
    e.complete(&hash);
    e.tick().await;
    arr::ingest::CRASH_AT
        .lock()
        .unwrap()
        .retain(|(g, _)| *g != id);
    e.state
        .store
        .blocking(|c| {
            Ok(c.execute(
                "UPDATE import_journal SET backup_ino = backup_ino + 1000000",
                [],
            )?)
        })
        .unwrap();
    e.restart().await;
    assert!(!old.exists());
    no_leftovers(&e.tv);
    assert!(
        e.tv.join(format!("Parity Show/Season 1/{proper}.mkv"))
            .is_file()
    );
}

/// An ffprobe that runs `script` first for anything but `-version` (`$*` is its arguments),
/// then the real one. The folder is the script's and must outlive the test.
#[cfg(unix)]
fn scripted_ffprobe(script: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("ffprobe");
    write_ffprobe(&p, script);
    (tmp, p)
}

#[cfg(unix)]
fn write_ffprobe(p: &Path, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(
        p,
        format!(
            "#!/bin/sh\ncase \"$*\" in *-version*) ;; *)\n{script}\n;; esac\nexec {} \"$@\"\n",
            ff("ffprobe").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)] // a shell-script ffprobe
#[tokio::test]
async fn a_file_that_takes_the_name_during_the_import_is_never_overwritten() {
    for links in [true, false] {
        let (tmp, script) = scripted_ffprobe("");
        let e = parity(
            ExecOptions {
                tv_extra: "revision_upgrades = true\ncopy_using_hardlinks = false\n".into(),
                library_extra: format!("ffprobe = '{}'\n", script.display()),
                ..Default::default()
            },
            true,
        )
        .await;
        let old = place_old_file(&e);
        let original = std::fs::read(&old).unwrap();
        let (id, hash, proper) = grab_proper(&e).await;
        if !links {
            no_hard_links(&id);
        }
        // While the staged copy is probed, another application puts its file at the new name.
        let theirs = old.with_file_name(format!("{proper}.mkv"));
        let waiting = tmp.path().join("theirs.mkv");
        std::fs::write(&waiting, b"theirs").unwrap();
        write_ffprobe(
            &script,
            &format!(
                "case \"$*\" in *.um-import-*) mv '{}' '{}';; esac",
                waiting.display(),
                theirs.display()
            ),
        );
        e.complete(&hash);
        e.tick().await;
        let g = e.grab_row(&id);
        assert_eq!(g.state, "import_blocked", "{links}: {:?}", g.last_error);
        assert!(g.last_error.unwrap().contains("cannot publish"), "{links}");
        assert_eq!(std::fs::read(&theirs).unwrap(), b"theirs", "{links}");
        assert_eq!(std::fs::read(&old).unwrap(), original, "{links}");
        no_leftovers(&e.tv);
    }
}

#[tokio::test]
async fn an_original_whose_place_was_taken_is_kept_until_it_can_go_back() {
    let mut e = parity(ExecOptions::default(), true).await;
    let old = place_old_file(&e);
    let backup = old.with_file_name(".um-backup-900-00112233445566aa.orig");
    std::fs::rename(&old, &backup).unwrap();
    let original = std::fs::read(&backup).unwrap();
    std::fs::write(&old, b"someone else's file").unwrap();
    let tv = e.tv.display().to_string();
    let (backup_s, b) = (backup.display().to_string(), ino(&backup) as i64);
    e.state
        .store
        .blocking(move |c| {
            c.execute("INSERT INTO grabs (id, media_id, target, release_ref, info_hash, title, category, save_path, remove_completed, remove_failed, origin, payload_kind, payload, state, active, next_attempt_at, created_at, updated_at)
                       VALUES ('grb_000000000000000000000001', 'series:tvdb:999002', 'episode:tvdb:999002:1:1', 'rel_x', ?1, 't', 'tv-sonarr', '/downloads', 1, 1, 'interactive', 'magnet', x'00', 'importing', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')", ["b".repeat(40)])?;
            c.execute("INSERT INTO import_journal (id, grab_id, source, root, dest, targets, size, method, state, replaced_path, backup, backup_ino, updated_at) VALUES (900, 'grb_000000000000000000000001', '/x', ?1, 'Parity Show/Season 1/new.mkv', '[]', 1, 'hardlink', 'backed_up', ?2, ?3, ?4, '2026-01-01T00:00:00Z')",
                rusqlite::params![tv, format!("Parity Show/Season 1/{OLD}"), backup_s, b])?;
            Ok(())
        })
        .unwrap();
    let state = |e: &Exec| -> String {
        e.state
            .store
            .blocking(|c| {
                Ok(
                    c.query_row("SELECT state FROM import_journal WHERE id = 900", [], |r| {
                        r.get(0)
                    })?,
                )
            })
            .unwrap()
    };
    let recovery = e.restart().await;
    assert_eq!(state(&e), "backed_up", "not done: {recovery}");
    assert_eq!(std::fs::read(&old).unwrap(), b"someone else's file");
    assert_eq!(std::fs::read(&backup).unwrap(), original);
    // An empty file (what a stop part way leaves on a drive without hard links) may be
    // someone's too.
    std::fs::write(&old, b"").unwrap();
    e.restart().await;
    assert_eq!(state(&e), "backed_up");
    assert_eq!(std::fs::read(&backup).unwrap(), original);
    assert!(old.exists());
    // The place is free again: the original goes back. A stop between its two steps (linked to
    // its name, the backup name still there) is finished.
    std::fs::remove_file(&old).unwrap();
    std::fs::hard_link(&backup, &old).unwrap();
    e.restart().await;
    assert_eq!(state(&e), "rolled_back");
    assert_eq!(std::fs::read(&old).unwrap(), original);
    assert!(!backup.exists());
}

#[cfg(unix)] // a shell-script ffprobe
#[tokio::test]
async fn an_original_that_could_not_be_put_back_is_put_back_by_the_next_attempt() {
    let (tmp, script) = scripted_ffprobe("");
    let e = parity(
        ExecOptions {
            tv_extra: "revision_upgrades = true\ncopy_using_hardlinks = false\n".into(),
            library_extra: format!("ffprobe = '{}'\n", script.display()),
            ..Default::default()
        },
        true,
    )
    .await;
    let old = place_old_file(&e);
    let original = std::fs::read(&old).unwrap();
    let (id, hash, proper) = grab_proper(&e).await;
    // The new name is taken while the staged copy is probed, and the original cannot go back.
    let new = old.with_file_name(format!("{proper}.mkv"));
    let waiting = tmp.path().join("theirs.mkv");
    std::fs::write(&waiting, b"theirs").unwrap();
    write_ffprobe(
        &script,
        &format!(
            "case \"$*\" in *.um-import-*) mv '{}' '{}';; esac",
            waiting.display(),
            new.display()
        ),
    );
    arr::ingest::CRASH_AT
        .lock()
        .unwrap()
        .push((id.clone(), "no_restore"));
    e.complete(&hash);
    e.tick().await;
    arr::ingest::CRASH_AT
        .lock()
        .unwrap()
        .retain(|(g, _)| *g != id);
    let g = e.grab_row(&id);
    assert_eq!(g.state, "import_blocked", "{:?}", g.last_error);
    assert!(g.last_error.unwrap().contains("the original"));
    assert!(!old.exists());
    assert_eq!(unfinished_rows(&e), 1, "not taken as rolled back");
    // The next attempt puts it back first, then replaces it as usual.
    std::fs::remove_file(&new).unwrap();
    write_ffprobe(&script, &format!("[ -f '{}' ] || exit 1", old.display()));
    e.tick_at(hours(7)).await;
    let g = e.grab_row(&id);
    assert_eq!(g.state, "imported", "{:?}", g.last_error);
    assert!(new.is_file() && !old.exists());
    assert_ne!(std::fs::read(&new).unwrap(), original);
    no_leftovers(&e.tv);
}

#[cfg(unix)] // a shell-script ffprobe
#[tokio::test]
async fn a_file_that_took_the_name_is_not_removed_by_recovery_without_hard_links() {
    let (tmp, script) = scripted_ffprobe("");
    let mut e = parity(
        ExecOptions {
            tv_extra: "revision_upgrades = true\ncopy_using_hardlinks = false\n".into(),
            library_extra: format!("ffprobe = '{}'\n", script.display()),
            ..Default::default()
        },
        true,
    )
    .await;
    let old = place_old_file(&e);
    let (id, hash, proper) = grab_proper(&e).await;
    // An empty file takes the new name while the staged copy is probed, and the original cannot
    // go back at once.
    let theirs = old.with_file_name(format!("{proper}.mkv"));
    let waiting = tmp.path().join("theirs.mkv");
    std::fs::write(&waiting, b"").unwrap();
    write_ffprobe(
        &script,
        &format!(
            "case \"$*\" in *.um-import-*) mv '{}' '{}';; esac",
            waiting.display(),
            theirs.display()
        ),
    );
    no_hard_links(&id);
    arr::ingest::CRASH_AT
        .lock()
        .unwrap()
        .push((id.clone(), "no_restore"));
    e.complete(&hash);
    e.tick().await;
    assert_eq!(unfinished_rows(&e), 1);
    assert!(theirs.is_file() && !old.exists());
    e.restart().await;
    assert_eq!(unfinished_rows(&e), 0);
    assert!(theirs.is_file(), "never this import's");
    assert!(old.is_file(), "the original is back");
}

// ------------------------------------------------------------- ffprobe itself in trouble

#[cfg(unix)] // a shell-script ffprobe
#[tokio::test]
async fn an_ffprobe_that_does_not_work_never_blames_the_release() {
    let (_tmp, script) = scripted_ffprobe("");
    let e = start_exec(ExecOptions {
        library_extra: format!("ffprobe = '{}'\n", script.display()),
        ..Default::default()
    })
    .await;
    let (id, hash) = grab_movie(&e).await;
    e.complete(&hash);
    let mut at = 0;
    for (what, broken) in [
        ("gone", None),
        ("killed", Some("kill -9 $$")),
        (
            "a library is missing",
            Some("echo 'ffprobe: error while loading shared libraries: x.so' >&2; exit 127"),
        ),
        (
            "the drive failed",
            Some("echo 'file:/x.mkv: Input/output error' >&2; exit 1"),
        ),
        ("no answer", Some("exit 0")),
    ] {
        match broken {
            None => std::fs::remove_file(&script).unwrap(),
            Some(s) => write_ffprobe(&script, s),
        }
        e.tick_at(hours(at)).await;
        at += 7;
        let g = e.grab_row(&id);
        assert_eq!(
            g.state, "import_blocked",
            "{what}: {:?} {:?}",
            g.failure, g.last_error
        );
        assert!(g.last_error.unwrap().contains("ffprobe"), "{what}");
        assert_eq!(blocklisted(&e).await, 0, "{what}");
    }
    for why in [
        "Stale file handle",
        "No such device",
        "No such device or address",
        "Transport endpoint is not connected",
        "Host is down",
        "Connection timed out",
    ] {
        write_ffprobe(&script, &format!("echo 'file:/x.mkv: {why}' >&2; exit 1"));
        e.tick_at(hours(at)).await;
        at += 7;
        let g = e.grab_row(&id);
        assert_eq!(g.state, "import_blocked", "{why}: {:?}", g.failure);
        assert!(g.last_error.unwrap().contains(why));
    }
    write_ffprobe(&script, "");
    e.tick_at(hours(at)).await;
    let g = e.grab_row(&id);
    assert_eq!(g.state, "imported", "{:?}", g.last_error);
}

// ------------------------------------------------------------- the library changes meanwhile

#[cfg(unix)] // a shell-script ffprobe
#[tokio::test]
async fn a_newer_file_put_in_place_of_the_original_during_the_import_is_kept() {
    let (tmp, script) = scripted_ffprobe("");
    let e = parity(
        ExecOptions {
            tv_extra: "revision_upgrades = true\n".into(),
            library_extra: format!("ffprobe = '{}'\n", script.display()),
            ..Default::default()
        },
        true,
    )
    .await;
    let old = place_old_file(&e);
    let (id, hash, proper) = grab_proper(&e).await;
    // While the download is probed, the owned file is replaced with a better one.
    let better = tmp.path().join("better.mkv");
    std::fs::write(&better, b"a better copy").unwrap();
    write_ffprobe(
        &script,
        &format!(
            "case \"$*\" in *PROPER*) mv '{}' '{}';; esac",
            better.display(),
            old.display()
        ),
    );
    e.complete(&hash);
    e.tick().await;
    assert!(!better.exists(), "swapped during the import");
    let g = e.grab_row(&id);
    assert_eq!(g.state, "import_blocked", "{:?}", g.last_error);
    assert!(g.last_error.unwrap().contains("changed"));
    assert_eq!(std::fs::read(&old).unwrap(), b"a better copy");
    assert!(!old.with_file_name(format!("{proper}.mkv")).exists());
    no_leftovers(&e.tv);
}

#[cfg(unix)] // a shell-script ffprobe
#[tokio::test]
async fn a_newer_file_put_in_place_of_the_original_during_the_scan_is_kept() {
    let (tmp, script) = scripted_ffprobe("");
    let e = parity(
        ExecOptions {
            tv_extra: "revision_upgrades = true\n".into(),
            library_extra: format!("ffprobe = '{}'\n", script.display()),
            ..Default::default()
        },
        true,
    )
    .await;
    let old = place_old_file(&e);
    let (id, hash, _) = grab_proper(&e).await;
    // The scan before the import has the owned file to probe, and it is replaced meanwhile.
    e.state
        .store
        .blocking(|c| Ok(c.execute("UPDATE files SET probe = NULL", [])?))
        .unwrap();
    let better = tmp.path().join("better.mkv");
    std::fs::write(&better, mkv(4)).unwrap();
    write_ffprobe(
        &script,
        &format!(
            "case \"$*\" in *{OLD}*) [ ! -f '{0}' ] || mv '{0}' '{1}';; esac",
            better.display(),
            old.display()
        ),
    );
    e.complete(&hash);
    e.tick().await;
    assert!(!better.exists(), "swapped during the scan");
    let g = e.grab_row(&id);
    assert_eq!(g.state, "import_blocked", "{:?}", g.last_error);
    assert!(g.last_error.unwrap().contains("changed"));
    assert_eq!(std::fs::read(&old).unwrap(), mkv(4));
    no_leftovers(&e.tv);
}

#[tokio::test]
async fn an_owned_file_with_no_recorded_time_is_still_upgraded() {
    let e = parity(revisions(), true).await;
    let old = place_old_file(&e);
    // A name the scan does not attribute, so it never fills in the time.
    let odd = old.with_file_name("old copy.mkv");
    std::fs::rename(&old, &odd).unwrap();
    e.state
        .store
        .blocking(|c| {
            Ok(c.execute(
                "UPDATE files SET path = 'Parity Show/Season 1/old copy.mkv', mtime = NULL WHERE path LIKE 'Parity Show/%'",
                [],
            )?)
        })
        .unwrap();
    let (id, hash, proper) = grab_proper(&e).await;
    e.complete(&hash);
    e.tick().await;
    let g = e.grab_row(&id);
    assert_eq!(g.state, "imported", "{:?}", g.last_error);
    assert!(!odd.exists());
    assert!(odd.with_file_name(format!("{proper}.mkv")).is_file());
}

#[cfg(unix)] // Unix permissions
#[tokio::test]
async fn an_import_waits_while_the_destination_cannot_be_looked_through() {
    use std::os::unix::fs::PermissionsExt;
    let e = parity(ExecOptions::default(), true).await;
    let title = "Parity.Show.S01E02.1080p.WEB-DL.x264-UM";
    let (id, hash) = grab_episode(&e, 2, title, vec![(format!("{title}.mkv"), mkv(2))]).await;
    e.complete(&hash);
    // A folder of the show that cannot be listed: it may hold this very episode.
    let closed = e.tv.join("Parity Show/More");
    std::fs::create_dir(&closed).unwrap();
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&closed).is_ok() {
        eprintln!("running with privileges that ignore file modes; skipping");
        return;
    }
    e.tick().await;
    let g = e.grab_row(&id);
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(g.state, "import_blocked", "{:?}", g.last_error);
    assert!(g.last_error.unwrap().contains("could not be reconciled"));
    e.tick_at(hours(7)).await;
    let g = e.grab_row(&id);
    assert_eq!(g.state, "imported", "{:?}", g.last_error);
}

#[cfg(unix)] // Unix permissions
#[tokio::test]
async fn an_import_waits_while_the_library_folder_cannot_be_listed() {
    use std::os::unix::fs::PermissionsExt;
    let e = parity(ExecOptions::default(), true).await;
    let title = "Parity.Show.S01E02.1080p.WEB-DL.x264-UM";
    let (id, hash) = grab_episode(&e, 2, title, vec![(format!("{title}.mkv"), mkv(2))]).await;
    e.complete(&hash);
    // It can be looked into and written to, but not listed.
    std::fs::set_permissions(&e.tv, std::fs::Permissions::from_mode(0o300)).unwrap();
    if std::fs::read_dir(&e.tv).is_ok() {
        eprintln!("running with privileges that ignore file modes; skipping");
        return;
    }
    e.tick().await;
    let g = e.grab_row(&id);
    std::fs::set_permissions(&e.tv, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(g.state, "import_blocked", "{:?}", g.last_error);
    assert!(g.last_error.unwrap().contains("could not be reconciled"));
    e.tick_at(hours(7)).await;
    let g = e.grab_row(&id);
    assert_eq!(g.state, "imported", "{:?}", g.last_error);
}
